//! `--window`: a live preview of the displayed frame.
//!
//! The emulator runs on a worker thread, one video field at a time. After
//! each field it streams new EE/IOP console text to stdout and offers the
//! displayed frame to the window, which lives on the main thread (Windows
//! delivers window messages there). Frames are offered with `try_send`, so
//! emulation never waits for the window and the window never waits for a
//! slow emulator.
//!
//! Emulation is paced to a real NTSC console: a field that finishes early
//! waits for its time, and one that finishes late does not make the next
//! ones hurry to catch up. The title shows emulated fields per second,
//! speed relative to a real console and the EE program counter. Escape or closing the window
//! stops emulation; the caller then prints the usual report.
//!
//! Console text also goes to a console window ([`crate::console`]), over
//! a channel that never drops text.
//!
//! F1 saves the whole machine to the save state file and F3 loads it
//! ([`crate::save_state`]); the worker does it between fields.
//!
//! Controller port 1 is driven from the keyboard (in either window) and
//! from a virtual controller window ([`crate::controller`]); the input
//! reaches the emulator through [`SharedPad`], once per field.

use std::{
    io::Write,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc::{Receiver, Sender, SyncSender, channel, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

use minifb::{Key, KeyRepeat, ScaleMode, Window, WindowOptions};
use ps2_ee::EeError;
use ps2_gs::Frame;
use ps2_system::System;

use crate::{
    console::{ConsoleWindow, Source},
    controller::{self, Controller},
    debugging::Session,
    input::{STICKS_CENTERED, SharedPad},
    save_state,
};

/// Initial window size (the OSD's display size).
const WIDTH: usize = 640;
const HEIGHT: usize = 448;
/// Real NTSC field rate, for pacing and the speed percentage.
const NTSC_FIELDS_PER_SECOND: f64 = 59.94;
/// How often the title statistics refresh.
const TITLE_INTERVAL: Duration = Duration::from_millis(500);

/// What the window asks the worker to do with the save state file
/// (F1 and F3), in a shared [`AtomicU8`].
mod state_request {
    pub(super) const NONE: u8 = 0;
    pub(super) const SAVE: u8 = 1;
    pub(super) const LOAD: u8 = 2;
}

/// What the worker reports after each field.
struct Update {
    /// The displayed frame, if one is ready and the display is on.
    frame: Option<Frame>,
    ee_pc: u32,
    /// Fields emulated so far.
    fields: u64,
    /// EE cycles run so far.
    executed: u64,
}

struct Image {
    width: usize,
    height: usize,
    pixels: Vec<u32>,
}

/// The system after the run and how the run ended.
pub(crate) struct Outcome {
    pub(crate) system: System,
    pub(crate) result: Result<(), EeError>,
    /// EE cycles run.
    pub(crate) executed: u64,
    /// Wall-clock time spent emulating.
    pub(crate) seconds: f64,
}

/// Runs `system` for up to `steps` EE cycles while showing its
/// display in a window titled `name`, under `session` if a debug server
/// was asked for. F1 and F3 save to and load from `state`.
pub(crate) fn run(
    system: System,
    steps: u64,
    name: &str,
    session: Option<Session>,
    state: std::path::PathBuf,
) -> Result<Outcome, String> {
    let options = WindowOptions {
        resize: true,
        scale_mode: ScaleMode::AspectRatioStretch,
        ..Default::default()
    };
    let mut window = Window::new(&format!("ps2 - {name}"), WIDTH, HEIGHT, options)
        .map_err(|e| format!("cannot open a window: {e}"))?;
    window.set_target_fps(60);

    let mut console = ConsoleWindow::open()?;
    let mut controller = Controller::open()?;
    println!("controller port 1 keys: {}", controller::KEY_HELP);
    println!("save state: F1 saves, F3 loads ({})", state.display());

    let stop = Arc::new(AtomicBool::new(false));
    let request = Arc::new(AtomicU8::new(state_request::NONE));
    let pad = Arc::new(SharedPad::default());
    let (sender, receiver) = sync_channel(1);
    let (console_sender, console_receiver) = channel();
    let worker = {
        let (stop, pad, request) = (Arc::clone(&stop), Arc::clone(&pad), Arc::clone(&request));
        let worker = Worker { stop, pad, request, state, sender, console: console_sender };
        thread::Builder::new()
            .name("emulator".into())
            .spawn(move || emulate(system, steps, &worker, session))
            .map_err(|e| format!("cannot start the emulator thread: {e}"))?
    };

    let windows = Windows {
        display: &mut window,
        console: Some(&mut console),
        controller: Some(&mut controller),
    };
    let shown = show(windows, &pad, &request, &receiver, &console_receiver, name, &worker);
    stop.store(true, Ordering::Relaxed);
    let outcome = worker.join().map_err(|_| "the emulator thread panicked".to_string())?;
    shown.map(|()| outcome)
}

/// The windows the UI thread drives. The console and controller windows
/// are optional: closing either keeps emulation running.
struct Windows<'a> {
    display: &'a mut Window,
    console: Option<&'a mut ConsoleWindow>,
    controller: Option<&'a mut Controller>,
}

/// Presents frames and console text until the display window closes,
/// Escape is pressed or the worker finishes.
fn show(
    mut windows: Windows<'_>,
    pad: &SharedPad,
    request: &AtomicU8,
    receiver: &Receiver<Update>,
    console_receiver: &Receiver<(Source, Vec<u8>)>,
    name: &str,
    worker: &thread::JoinHandle<Outcome>,
) -> Result<(), String> {
    let mut image = Image { width: WIDTH, height: HEIGHT, pixels: vec![0; WIDTH * HEIGHT] };
    let mut last_title = Instant::now();
    let (mut last_fields, mut last_executed) = (0, 0);
    loop {
        let window = &mut *windows.display;
        if !window.is_open() || window.is_key_down(Key::Escape) || worker.is_finished() {
            break;
        }
        if window.is_key_pressed(Key::F1, KeyRepeat::No) {
            request.store(state_request::SAVE, Ordering::Relaxed);
        } else if window.is_key_pressed(Key::F3, KeyRepeat::No) {
            request.store(state_request::LOAD, Ordering::Relaxed);
        }
        if windows.controller.as_ref().is_some_and(|c| !c.is_open()) {
            windows.controller = None;
        }
        if windows.console.as_ref().is_some_and(|c| !c.is_open()) {
            windows.console = None;
        }

        let (mut held, sticks) =
            windows.controller.as_mut().map_or((0, STICKS_CENTERED), |c| c.poll());
        held |= controller::keyboard_buttons(window);
        pad.publish(held, sticks);
        if let Some(controller) = windows.controller.as_mut() {
            controller.show(held)?;
        }

        for (source, text) in console_receiver.try_iter() {
            if let Some(console) = windows.console.as_mut() {
                console.push(source, &text);
            }
        }
        if let Some(console) = windows.console.as_mut() {
            console.update()?;
        }

        if let Some(update) = receiver.try_iter().last() {
            if let Some(frame) = update.frame {
                image = Image {
                    width: frame.width as usize,
                    height: frame.height as usize,
                    pixels: frame
                        .rgba
                        .chunks_exact(4)
                        .map(|p| u32::from_be_bytes([0, p[0], p[1], p[2]]))
                        .collect(),
                };
            }
            let elapsed = last_title.elapsed();
            if elapsed >= TITLE_INTERVAL {
                let seconds = elapsed.as_secs_f64();
                let rate = (update.fields - last_fields) as f64 / seconds;
                let mhz = (update.executed - last_executed) as f64 / seconds / 1e6;
                window.set_title(&format!(
                    "ps2 - {name} | {rate:.1} fields/s ({:.0}% speed) | EE {mhz:.1} MHz | EE pc {:08x}",
                    100.0 * rate / NTSC_FIELDS_PER_SECOND,
                    update.ee_pc,
                ));
                (last_title, last_fields, last_executed) =
                    (Instant::now(), update.fields, update.executed);
            }
        }
        window
            .update_with_buffer(&image.pixels, image.width, image.height)
            .map_err(|e| format!("cannot draw the window: {e}"))?;
    }
    Ok(())
}

/// What the worker shares with the window.
struct Worker {
    stop: Arc<AtomicBool>,
    pad: Arc<SharedPad>,
    /// A [`state_request`] from the window.
    request: Arc<AtomicU8>,
    /// The save state file.
    state: std::path::PathBuf,
    sender: SyncSender<Update>,
    console: Sender<(Source, Vec<u8>)>,
}

/// The worker: runs one field at a time, no faster than a real console,
/// until `steps`, an error or `stop`.
fn emulate(
    mut system: System,
    steps: u64,
    worker: &Worker,
    mut session: Option<Session>,
) -> Outcome {
    let Worker { stop, pad, sender, console, .. } = worker;
    let field = system.timing().field_cycles;
    let started = Instant::now();
    // Cycles run are counted by field: loading a save state moves the
    // EE's clock.
    let mut remaining = steps;
    let mut fields = 0;
    let mut result = Ok(());
    let field_time = Duration::from_secs_f64(1.0 / NTSC_FIELDS_PER_SECOND);
    let mut due = Instant::now();
    // The number of the last frame sent to the window.
    let mut shown = 0;
    while remaining > 0 && result.is_ok() && !stop.load(Ordering::Relaxed) {
        let chunk = field.min(remaining);
        match worker.request.swap(state_request::NONE, Ordering::Relaxed) {
            state_request::SAVE => {
                report_state(save_state::save(&mut system, &worker.state), console);
            }
            state_request::LOAD => {
                report_state(save_state::load(&mut system, &worker.state), console);
                // The loaded machine's time starts now.
                due = Instant::now();
            }
            _ => {}
        }
        if let Some(port) = system.bus.sio2.pad_mut(0) {
            port.input = pad.take();
        }
        result = match session.as_mut() {
            Some(session) => session.run_field(&mut system, chunk, stop),
            None => system.run(chunk),
        };
        remaining -= chunk;
        fields += 1;
        stream_console(&mut system, console, session.as_ref());
        // Asked for without waiting: the GS renderer's thread (and the
        // GPU) go on with this field while the next one is emulated, and
        // the frame shows once they are done with it.
        system.bus.graphics.present();
        let frame = system.bus.graphics.presented_after(shown).and_then(|(number, frame)| {
            shown = number;
            frame
        });
        let update = Update { frame, ee_pc: system.ee.pc(), fields, executed: steps - remaining };
        // A full channel means the window has not shown the last frame
        // yet; drop this one rather than wait.
        let _ = sender.try_send(update);
        let now = Instant::now();
        due = next_due(due, now, field_time);
        if let Some(early) = due.checked_duration_since(now) {
            thread::sleep(early);
        }
    }
    Outcome {
        executed: steps - remaining,
        seconds: started.elapsed().as_secs_f64(),
        system,
        result,
    }
}

/// Fields the machine may be late and still catch up.
const LATE_FIELDS: u32 = 3;

/// When the field after the one that was to end at `due`, and ended at
/// `now`, is to end.
///
/// Lateness carries over, so short fields make up for long ones: a game
/// drawing 30 frames a second does most of a frame's work in one field and
/// little in the next, and is on time if both together are. Only
/// [`LATE_FIELDS`] of it do, or a machine that was held up for long (or is
/// too slow for a scene) would run too fast afterwards.
fn next_due(due: Instant, now: Instant, field: Duration) -> Instant {
    let due = due + field;
    let late = now.saturating_duration_since(due);
    due + late.saturating_sub(field * LATE_FIELDS)
}

/// Prints how a save or load went, in the console window too.
fn report_state(outcome: Result<String, String>, console: &Sender<(Source, Vec<u8>)>) {
    let line = match outcome {
        Ok(message) => format!("{message}\n"),
        Err(message) => format!("save state: {message}\n"),
    };
    print!("{line}");
    let _ = console.send((Source::Ee, line.into_bytes()));
}

/// Prints console text produced since the last call and sends it to the
/// console window.
fn stream_console(
    system: &mut System,
    console: &Sender<(Source, Vec<u8>)>,
    session: Option<&Session>,
) {
    let ee = system.bus.take_console_output();
    let iop = system.bus.iop_console.take();
    if ee.is_empty() && iop.is_empty() {
        return;
    }
    if let Some(session) = session {
        session.console(&ee, &iop);
    }
    {
        let mut out = std::io::stdout().lock();
        // Console output is best effort: a closed stdout must not stop emulation.
        let _ = out.write_all(&ee).and_then(|()| out.write_all(&iop)).and_then(|()| out.flush());
    }
    // A closed console window has dropped its receiver; that is fine.
    for (source, text) in [(Source::Ee, ee), (Source::Iop, iop)] {
        if !text.is_empty() {
            let _ = console.send((source, text));
        }
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::*;

    /// How long fields of `work` milliseconds each take, paced.
    fn paced(work: &[u64]) -> Duration {
        let field = Duration::from_millis(16);
        let start = Instant::now();
        let (mut now, mut due) = (start, start);
        for &work in work {
            now += Duration::from_millis(work);
            due = next_due(due, now, field);
            now = now.max(due);
        }
        now - start
    }

    #[test]
    fn a_short_field_makes_up_for_a_long_one() {
        assert_eq!(paced(&[26, 4].repeat(10)), Duration::from_millis(20 * 16));
        assert_eq!(paced(&[1; 20]), Duration::from_millis(20 * 16), "never early");
        assert_eq!(paced(&[20; 20]), Duration::from_millis(20 * 20), "too slow throughout");
    }

    #[test]
    fn a_long_stop_is_not_made_up_for() {
        // One second lost: only three fields of it are caught up.
        let mut work = vec![1000];
        work.extend([0; 100]);
        assert_eq!(paced(&work), Duration::from_millis(1000 + 100 * 16 - 3 * 16));
    }
}
