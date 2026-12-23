//! CDP's Media, Input and Cheats services. They call the `ps2debug`
//! handlers (frames, pads, patches) and convert, so both protocols share
//! one frame capture, one set of held pad input and one patch list.

use tokio_stream::{StreamExt, wrappers::BroadcastStream};
use tonic::{Request, Response, Status, Streaming};

use super::{CHEAT_FORMAT, Cdp, Reply, Streamed, describe};
use crate::{
    cdp_proto::{
        self as cdp, ImageFormat, cheats_server::Cheats, input_server::Input, media_server::Media,
    },
    proto::{self, media_server::Media as _, pads_server::Pads as _, patches_server::Patches as _},
};

fn frame_from_ps2(image: proto::FrameImage, format: i32) -> Result<cdp::Frame, Status> {
    match ImageFormat::try_from(format) {
        Ok(ImageFormat::Unspecified | ImageFormat::Rgba8) => {}
        _ => {
            return Err(Status::unimplemented(
                "frames are raw RGBA8 here (no PNG or JPEG encoder)",
            ));
        }
    }
    Ok(cdp::Frame {
        screen: "main".into(),
        frame: image.field,
        emulated_ns: 0,
        width: image.width,
        height: image.height,
        format: ImageFormat::Rgba8.into(),
        data: image.rgba,
        source: "native".into(),
    })
}

fn check_screen(screen: &str) -> Result<(), Status> {
    match screen {
        "" | "main" => Ok(()),
        other => Err(Status::not_found(format!("no screen {other:?}"))),
    }
}

#[tonic::async_trait]
impl Media for Cdp {
    async fn screenshot(&self, request: Request<cdp::ScreenshotRequest>) -> Reply<cdp::Frame> {
        let request = request.into_inner();
        check_screen(&request.screen)?;
        let image = self.0.screenshot(Request::new(proto::Empty {})).await?.into_inner();
        Ok(Response::new(frame_from_ps2(image, request.format)?))
    }

    type FramesStream = Streamed<cdp::Frame>;

    async fn frames(&self, request: Request<cdp::FramesRequest>) -> Reply<Self::FramesStream> {
        let request = request.into_inner();
        for screen in &request.screens {
            check_screen(screen)?;
        }
        let format = request.format;
        frame_from_ps2(proto::FrameImage::default(), format)?;
        let frames = self
            .0
            .frames(Request::new(proto::FramesRequest { max_fps: request.max_fps }))
            .await?
            .into_inner()
            .map(move |image| image.and_then(|image| frame_from_ps2(image, format)));
        Ok(Response::new(Box::pin(frames)))
    }

    type AudioStream = Streamed<cdp::AudioChunk>;

    async fn audio(&self, _: Request<cdp::AudioRequest>) -> Reply<Self::AudioStream> {
        // A lagging client misses chunks: late sound is of no use.
        let chunks = BroadcastStream::new(self.0.shared.audio.subscribe())
            .filter_map(|chunk| chunk.ok().map(Ok));
        Ok(Response::new(Box::pin(chunks)))
    }
}

/// A CDP port id ("port-1", "port-2") as a `ps2debug` pad port (0, 1).
fn pad_port(id: &str) -> Result<u32, Status> {
    match id {
        "port-1" => Ok(0),
        "port-2" => Ok(1),
        other => Err(Status::not_found(format!("no input port {other:?}"))),
    }
}

/// Buttons and sticks from CDP control values: buttons pressed at 0.5 and over, sticks 0-255.
fn pad_input(
    controls: &std::collections::HashMap<String, f64>,
) -> Result<(Vec<i32>, Option<proto::Sticks>), Status> {
    let mut buttons = Vec::new();
    let mut sticks = [127u32; 4];
    let mut any_stick = false;
    for (id, &value) in controls {
        if let Some(bit) = describe::BUTTONS.iter().position(|&(b, _)| b == id) {
            if value >= 0.5 {
                buttons.push(bit as i32);
            }
        } else if let Some(axis) = describe::AXES.iter().position(|&(a, _)| a == id) {
            sticks[axis] = value.round().clamp(0.0, 255.0) as u32;
            any_stick = true;
        } else {
            return Err(Status::invalid_argument(format!("the DualShock 2 has no control {id:?}")));
        }
    }
    let sticks = any_stick.then(|| proto::Sticks {
        left_x: sticks[0],
        left_y: sticks[1],
        right_x: sticks[2],
        right_y: sticks[3],
    });
    Ok((buttons, sticks))
}

impl Cdp {
    async fn set_input(&self, request: cdp::SetInputRequest) -> Result<(), Status> {
        let port = pad_port(&request.port)?;
        if !request.pointers.is_empty() {
            return Err(Status::invalid_argument("the DualShock 2 has no pointer"));
        }
        let (buttons, sticks) = pad_input(&request.controls)?;
        if request.frames > 0 {
            let press = proto::PressRequest { port, buttons, sticks, fields: request.frames };
            self.0.press(Request::new(press)).await?;
        } else {
            self.0.hold(Request::new(proto::PadInputRequest { port, buttons, sticks })).await?;
        }
        Ok(())
    }
}

#[tonic::async_trait]
impl Input for Cdp {
    async fn set_device(
        &self,
        request: Request<cdp::SetInputDeviceRequest>,
    ) -> Reply<cdp::SetInputDeviceReply> {
        let request = request.into_inner();
        pad_port(&request.port)?;
        if request.device != describe::DUALSHOCK2 {
            return Err(Status::unimplemented("only the DualShock 2 is emulated"));
        }
        Ok(Response::new(cdp::SetInputDeviceReply {}))
    }

    async fn set(&self, request: Request<cdp::SetInputRequest>) -> Reply<cdp::SetInputReply> {
        self.set_input(request.into_inner()).await?;
        Ok(Response::new(cdp::SetInputReply {}))
    }

    async fn stream(
        &self,
        request: Request<Streaming<cdp::SetInputRequest>>,
    ) -> Reply<cdp::SetInputReply> {
        let mut states = request.into_inner();
        while let Some(state) = states.next().await {
            self.set_input(state?).await?;
        }
        Ok(Response::new(cdp::SetInputReply {}))
    }

    async fn release(
        &self,
        request: Request<cdp::ReleaseInputRequest>,
    ) -> Reply<cdp::ReleaseInputReply> {
        let port = request.into_inner().port;
        let ports = if port.is_empty() { vec![0, 1] } else { vec![pad_port(&port)?] };
        for port in ports {
            self.0.release(Request::new(proto::PadPort { port })).await?;
        }
        Ok(Response::new(cdp::ReleaseInputReply {}))
    }
}

/// A patch as a CDP cheat. The patch's name is the cheat's id (patches are keyed by name).
fn cheat_from_patch(info: &proto::PatchInfo, code: String) -> cdp::Cheat {
    cdp::Cheat {
        id: info.name.clone(),
        name: info.name.clone(),
        format: CHEAT_FORMAT.into(),
        code,
        enabled: info.enabled,
    }
}

#[tonic::async_trait]
impl Cheats for Cdp {
    async fn list(&self, _: Request<cdp::ListCheatsRequest>) -> Reply<cdp::ListCheatsReply> {
        let patches = self.0.list(Request::new(proto::Empty {})).await?.into_inner().patches;
        // ps2debug keeps the translated rows, not the text.
        let cheats = patches.iter().map(|p| cheat_from_patch(p, String::new())).collect();
        Ok(Response::new(cdp::ListCheatsReply { cheats }))
    }

    async fn add(&self, request: Request<cdp::AddCheatRequest>) -> Reply<cdp::AddCheatReply> {
        let cheat =
            request.into_inner().cheat.ok_or_else(|| Status::invalid_argument("no cheat given"))?;
        if cheat.format != CHEAT_FORMAT {
            return Err(Status::unimplemented(format!(
                "cheats are applied as {CHEAT_FORMAT}; convert {:?} first",
                cheat.format
            )));
        }
        let name = if cheat.name.is_empty() { cheat.id.clone() } else { cheat.name.clone() };
        let request =
            proto::SetPatchRequest { name, codes: cheat.code.clone(), enabled: cheat.enabled };
        let info = self.0.set(Request::new(request)).await?.into_inner();
        let errors = info.errors.iter().enumerate().map(|(k, e)| (k as u32, e.clone())).collect();
        Ok(Response::new(cdp::AddCheatReply {
            cheat: Some(cheat_from_patch(&info, cheat.code)),
            errors,
        }))
    }

    async fn remove(
        &self,
        request: Request<cdp::RemoveCheatRequest>,
    ) -> Reply<cdp::RemoveCheatReply> {
        let name = request.into_inner().id;
        self.0.remove(Request::new(proto::PatchRef { name })).await?;
        Ok(Response::new(cdp::RemoveCheatReply {}))
    }

    async fn set_enabled(
        &self,
        request: Request<cdp::SetCheatEnabledRequest>,
    ) -> Reply<cdp::SetCheatEnabledReply> {
        let request = request.into_inner();
        self.0
            .enable(Request::new(proto::EnablePatchRequest {
                name: request.id,
                enabled: request.enabled,
            }))
            .await?;
        Ok(Response::new(cdp::SetCheatEnabledReply {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_become_pad_buttons_and_sticks() {
        let controls =
            [("cross".to_owned(), 1.0), ("start".to_owned(), 0.2), ("l-stick-x".to_owned(), 300.0)]
                .into();
        let (buttons, sticks) = pad_input(&controls).unwrap();
        assert_eq!(buttons, vec![6]);
        let sticks = sticks.unwrap();
        assert_eq!(
            (sticks.left_x, sticks.left_y, sticks.right_x, sticks.right_y),
            (255, 127, 127, 127)
        );
        assert!(pad_input(&[("trigger".to_owned(), 1.0)].into()).is_err());
        assert_eq!(pad_port("port-2").unwrap(), 1);
        assert!(pad_port("port-3").is_err());
    }
}
