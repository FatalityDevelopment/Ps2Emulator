//! The Patches and Pads services, and applying both at the start of each
//! field on the emulation thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use ps2_debug::{
    AddressSpace,
    patch::{self, PatchMemory, Translation},
    space,
};
use ps2_sio2::PadInput;
use ps2_system::System;
use tonic::{Request, Response, Status};

use crate::{
    proto::{self, Empty, pads_server::Pads, patches_server::Patches},
    service::Service,
};

/// Controller ports.
const PORTS: usize = 2;
/// A press without a length lasts this many fields (a tenth of a second).
const DEFAULT_PRESS: u32 = 6;

type Reply<T> = Result<Response<T>, Status>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Patch {
    name: String,
    enabled: bool,
    translation: Translation,
    applied: u64,
}

/// What clients hold on one port.
#[derive(Clone, Copy, Default)]
struct Hold {
    /// Buttons, bit per [`proto::PadButton`].
    buttons: u16,
    sticks: Option<[u8; 4]>,
    /// Fields left of a press.
    fields_left: Option<u32>,
}

impl Hold {
    fn is_empty(&self) -> bool {
        self.buttons == 0 && self.sticks.is_none()
    }
}

/// Patches and held pad input, and what applying them needs to undo.
#[derive(Default)]
pub(crate) struct DeviceState {
    patches: Mutex<Vec<Patch>>,
    /// Patches runs so far (their timers count these).
    frame: Mutex<u32>,
    /// Any patch is enabled: the field start has work to do.
    patching: AtomicBool,
    holds: Mutex<[Hold; PORTS]>,
    /// Any hold: the field start has work to do.
    holding: AtomicBool,
    /// Per port: the input before the last override, and the override
    /// written, to put the input back when the frontend did not set it
    /// again (a frontend without a controller never does).
    applied: Mutex<[Option<(PadInput, PadInput)>; PORTS]>,
}

/// Main RAM through the bus, so code that patches change is recompiled.
struct Ram<'a>(&'a mut System);

impl PatchMemory for Ram<'_> {
    fn read(&mut self, address: u32, size: u8) -> u32 {
        let mut bytes = [0; 4];
        let bytes = &mut bytes[..size as usize];
        if space::read(self.0, AddressSpace::EeRam, u64::from(address), bytes).is_err() {
            return 0;
        }
        bytes.iter().rev().fold(0, |v, &b| v << 8 | u32::from(b))
    }

    fn write(&mut self, address: u32, size: u8, value: u32) {
        let bytes = value.to_le_bytes();
        let _ =
            space::write(self.0, AddressSpace::EeRam, u64::from(address), &bytes[..size as usize]);
    }

    fn write_iop(&mut self, address: u32, size: u8, value: u32) {
        let bytes = value.to_le_bytes();
        let _ =
            space::write(self.0, AddressSpace::IopRam, u64::from(address), &bytes[..size as usize]);
    }
}

impl DeviceState {
    /// Applies held input and patches; called at the start of each field.
    pub(crate) fn field_start(&self, system: &mut System) {
        if self.holding.load(Ordering::Relaxed) || lock(&self.applied).iter().any(Option::is_some) {
            self.apply_pads(system);
        }
        if self.patching.load(Ordering::Relaxed) {
            let mut frame = lock(&self.frame);
            *frame = frame.wrapping_add(1);
            let mut patches = lock(&self.patches);
            for patch in patches.iter_mut().filter(|p| p.enabled) {
                patch::apply(&patch.translation.rows, *frame, &mut Ram(system));
                patch.applied += 1;
            }
        }
    }

    fn apply_pads(&self, system: &mut System) {
        let mut holds = lock(&self.holds);
        let mut applied = lock(&self.applied);
        for port in 0..PORTS {
            let Some(pad) = system.bus.sio2.pad_mut(port) else { continue };
            // Undo the last override unless the frontend set the input since.
            if let Some((before, written)) = applied[port].take()
                && pad.input == written
            {
                pad.input = before;
            }
            let hold = &mut holds[port];
            if let Some(left) = hold.fields_left.as_mut() {
                if *left == 0 {
                    *hold = Hold::default();
                } else {
                    *left -= 1;
                }
            }
            if hold.is_empty() {
                continue;
            }
            let before = pad.input;
            let mut input = before;
            input.buttons &= !hold.buttons;
            for (bit, pressure) in input.pressure.iter_mut().enumerate() {
                if hold.buttons & (1 << bit) != 0 {
                    *pressure = 0xff;
                }
            }
            if let Some([lx, ly, rx, ry]) = hold.sticks {
                input.left_stick = (lx, ly);
                input.right_stick = (rx, ry);
            }
            pad.input = input;
            applied[port] = Some((before, input));
        }
        self.holding.store(holds.iter().any(|h| !h.is_empty()), Ordering::Relaxed);
    }

    fn patch_info(p: &Patch) -> proto::PatchInfo {
        proto::PatchInfo {
            name: p.name.clone(),
            enabled: p.enabled,
            rows: p.translation.rows.len() as u32,
            errors: p.translation.errors.clone(),
            warnings: p.translation.warnings.clone(),
            applied: p.applied,
        }
    }

    fn update_patching(&self, patches: &[Patch]) {
        self.patching.store(patches.iter().any(|p| p.enabled), Ordering::Relaxed);
    }

    fn pad_state(&self, port: usize, connected: bool) -> proto::PadState {
        let hold = lock(&self.holds)[port];
        proto::PadState {
            port: port as u32,
            held: (0..16).filter(|b| hold.buttons & (1 << b) != 0).collect(),
            sticks: hold.sticks.map(|[lx, ly, rx, ry]| proto::Sticks {
                left_x: u32::from(lx),
                left_y: u32::from(ly),
                right_x: u32::from(rx),
                right_y: u32::from(ry),
            }),
            fields_left: hold.fields_left.unwrap_or(0),
            connected,
        }
    }
}

fn port(port: u32) -> Result<usize, Status> {
    let port = port as usize;
    if port < PORTS { Ok(port) } else { Err(Status::invalid_argument("ports are 0 and 1")) }
}

fn buttons(list: &[i32]) -> Result<u16, Status> {
    list.iter().try_fold(0u16, |mask, &b| match b {
        0..=15 => Ok(mask | 1 << b),
        _ => Err(Status::invalid_argument(format!("no pad button {b}"))),
    })
}

fn sticks(s: Option<proto::Sticks>) -> Result<Option<[u8; 4]>, Status> {
    s.map(|s| {
        [s.left_x, s.left_y, s.right_x, s.right_y]
            .map(|v| u8::try_from(v).map_err(|_| Status::invalid_argument("sticks are 0-255")))
    })
    .map(|values| {
        let [a, b, c, d] = values;
        Ok([a?, b?, c?, d?])
    })
    .transpose()
}

impl Service {
    async fn connected(&self, port: usize) -> Result<bool, Status> {
        self.host.call(move |system, _| system.bus.sio2.pad_mut(port).is_some()).await
    }

    async fn hold(&self, port: usize, hold: Hold) -> Reply<proto::PadState> {
        let devices = &self.shared.devices;
        lock(&devices.holds)[port] = hold;
        devices.holding.store(true, Ordering::Relaxed);
        let connected = self.connected(port).await?;
        Ok(Response::new(devices.pad_state(port, connected)))
    }
}

#[tonic::async_trait]
impl Patches for Service {
    async fn set(&self, request: Request<proto::SetPatchRequest>) -> Reply<proto::PatchInfo> {
        let r = request.into_inner();
        if r.name.is_empty() {
            return Err(Status::invalid_argument("a patch needs a name"));
        }
        let patch = Patch {
            name: r.name,
            enabled: r.enabled,
            translation: patch::translate(&r.codes),
            applied: 0,
        };
        let info = DeviceState::patch_info(&patch);
        let devices = &self.shared.devices;
        let mut patches = lock(&devices.patches);
        match patches.iter_mut().find(|p| p.name == patch.name) {
            Some(existing) => *existing = patch,
            None => patches.push(patch),
        }
        devices.update_patching(&patches);
        Ok(Response::new(info))
    }

    async fn list(&self, _: Request<Empty>) -> Reply<proto::PatchList> {
        let patches =
            lock(&self.shared.devices.patches).iter().map(DeviceState::patch_info).collect();
        Ok(Response::new(proto::PatchList { patches }))
    }

    async fn enable(&self, request: Request<proto::EnablePatchRequest>) -> Reply<proto::PatchInfo> {
        let r = request.into_inner();
        let devices = &self.shared.devices;
        let mut patches = lock(&devices.patches);
        let patch = patches
            .iter_mut()
            .find(|p| p.name == r.name)
            .ok_or_else(|| Status::not_found(format!("no patch {:?}", r.name)))?;
        patch.enabled = r.enabled;
        let info = DeviceState::patch_info(patch);
        devices.update_patching(&patches);
        Ok(Response::new(info))
    }

    async fn remove(&self, request: Request<proto::PatchRef>) -> Reply<Empty> {
        let name = request.into_inner().name;
        let devices = &self.shared.devices;
        let mut patches = lock(&devices.patches);
        let before = patches.len();
        patches.retain(|p| p.name != name);
        devices.update_patching(&patches);
        if patches.len() == before {
            return Err(Status::not_found(format!("no patch {name:?}")));
        }
        Ok(Response::new(Empty {}))
    }
}

#[tonic::async_trait]
impl Pads for Service {
    async fn hold(&self, request: Request<proto::PadInputRequest>) -> Reply<proto::PadState> {
        let r = request.into_inner();
        let port = port(r.port)?;
        let hold =
            Hold { buttons: buttons(&r.buttons)?, sticks: sticks(r.sticks)?, fields_left: None };
        Service::hold(self, port, hold).await
    }

    async fn press(&self, request: Request<proto::PressRequest>) -> Reply<proto::PadState> {
        let r = request.into_inner();
        let port = port(r.port)?;
        let fields = if r.fields == 0 { DEFAULT_PRESS } else { r.fields };
        let hold = Hold {
            buttons: buttons(&r.buttons)?,
            sticks: sticks(r.sticks)?,
            fields_left: Some(fields),
        };
        Service::hold(self, port, hold).await
    }

    async fn release(&self, request: Request<proto::PadPort>) -> Reply<proto::PadState> {
        let port = port(request.into_inner().port)?;
        lock(&self.shared.devices.holds)[port] = Hold::default();
        let connected = self.connected(port).await?;
        Ok(Response::new(self.shared.devices.pad_state(port, connected)))
    }

    async fn get(&self, request: Request<proto::PadPort>) -> Reply<proto::PadState> {
        let port = port(request.into_inner().port)?;
        let connected = self.connected(port).await?;
        Ok(Response::new(self.shared.devices.pad_state(port, connected)))
    }
}

#[cfg(test)]
mod tests {
    use ps2_system::{BIOS_SIZE, Bios};

    use super::*;

    fn system() -> System {
        System::new(Bios::new(vec![0; BIOS_SIZE]).unwrap())
    }

    const CROSS: u16 = 1 << 6;
    const START: u16 = 1 << 11;

    #[test]
    fn holds_layer_over_the_frontend_and_come_off() {
        let mut system = system();
        let devices = DeviceState::default();
        // The frontend holds start.
        system.bus.sio2.pad_mut(0).unwrap().input.buttons = !START;
        lock(&devices.holds)[0] =
            Hold { buttons: CROSS, sticks: Some([0, 255, 127, 127]), fields_left: None };
        devices.holding.store(true, Ordering::Relaxed);
        devices.field_start(&mut system);
        let input = system.bus.sio2.pad_mut(0).unwrap().input;
        assert_eq!(input.buttons, !(START | CROSS), "both held");
        assert_eq!((input.left_stick, input.pressure[6]), ((0, 255), 0xff));

        // Released; with no frontend setting the input again, it comes off.
        lock(&devices.holds)[0] = Hold::default();
        devices.field_start(&mut system);
        assert_eq!(system.bus.sio2.pad_mut(0).unwrap().input.buttons, !START);
    }

    #[test]
    fn presses_end_by_themselves() {
        let mut system = system();
        let devices = DeviceState::default();
        lock(&devices.holds)[0] = Hold { buttons: CROSS, sticks: None, fields_left: Some(2) };
        devices.holding.store(true, Ordering::Relaxed);
        let held =
            |system: &mut System| system.bus.sio2.pad_mut(0).unwrap().input.buttons & CROSS == 0;
        let mut seen = Vec::new();
        for _ in 0..4 {
            devices.field_start(&mut system);
            seen.push(held(&mut system));
        }
        assert_eq!(seen, [true, true, false, false]);
    }

    #[test]
    fn enabled_patches_run_every_field() {
        let mut system = system();
        let devices = DeviceState::default();
        let patch = Patch {
            name: "x".into(),
            enabled: true,
            translation: patch::translate(
                "20030000 000003E7
30000001 00030004",
            ),
            applied: 0,
        };
        lock(&devices.patches).push(patch);
        devices.patching.store(true, Ordering::Relaxed);
        for _ in 0..3 {
            devices.field_start(&mut system);
        }
        let ram = system.bus.ram.as_slice();
        assert_eq!(u32::from_le_bytes(ram[0x30000..0x30004].try_into().unwrap()), 999);
        assert_eq!(ram[0x30004], 3, "incremented each field");
        assert_eq!(lock(&devices.patches)[0].applied, 3);
    }
}
