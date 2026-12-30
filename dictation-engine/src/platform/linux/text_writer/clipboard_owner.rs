use std::io::Write;
use std::os::fd::OwnedFd;
use std::sync::Arc;

use wayland_client::{
    delegate_noop, event_created_child,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{wl_registry, wl_seat::WlSeat},
    Connection, Dispatch, QueueHandle,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};

pub(super) type Snapshot = Vec<(String, Vec<u8>)>;

const DATA_CONTROL_MANAGER: &str = "zwlr_data_control_manager_v1";

fn lookup<'a>(snapshot: &'a Snapshot, mime: &str) -> Option<&'a [u8]> {
    snapshot.iter().find(|(m, _)| m == mime).map(|(_, b)| b.as_slice())
}

struct Owner {
    snapshot: Arc<Snapshot>,
    cancelled: bool,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Owner {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Owner: ignore WlSeat);
delegate_noop!(Owner: ZwlrDataControlManagerV1);
delegate_noop!(Owner: ignore ZwlrDataControlOfferV1);

impl Dispatch<ZwlrDataControlDeviceV1, ()> for Owner {
    fn event(
        state: &mut Self,
        _: &ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::Selection { id: Some(offer) } => offer.destroy(),
            zwlr_data_control_device_v1::Event::Finished => state.cancelled = true,
            _ => {}
        }
    }

    event_created_child!(Owner, ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ZwlrDataControlSourceV1, ()> for Owner {
    fn event(
        state: &mut Self,
        _: &ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                serve(Arc::clone(&state.snapshot), mime_type, fd);
            }
            zwlr_data_control_source_v1::Event::Cancelled => state.cancelled = true,
            _ => {}
        }
    }
}

fn serve(snapshot: Arc<Snapshot>, mime: String, fd: OwnedFd) {
    std::thread::spawn(move || {
        let mut file = std::fs::File::from(fd);
        if let Some(bytes) = lookup(&snapshot, &mime) {
            if let Err(e) = file.write_all(bytes) {
                tracing::debug!("Clipboard restore: writing {} failed: {}", mime, e);
            }
        }
    });
}

pub(super) fn data_control_available() -> anyhow::Result<bool> {
    let conn = Connection::connect_to_env()?;
    let (globals, _queue) = registry_queue_init::<Owner>(&conn)?;
    Ok(globals
        .contents()
        .with_list(|list| list.iter().any(|g| g.interface == DATA_CONTROL_MANAGER)))
}

pub(super) fn restore(snapshot: Snapshot) -> anyhow::Result<()> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<Owner>(&conn)?;
    let qh = queue.handle();
    let seat: WlSeat = globals.bind(&qh, 1..=4, ())?;
    let manager: ZwlrDataControlManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .map_err(|_| anyhow::anyhow!("compositor does not expose {DATA_CONTROL_MANAGER}"))?;

    let source = manager.create_data_source(&qh, ());
    for (mime, _) in &snapshot {
        source.offer(mime.clone());
    }
    let device = manager.get_data_device(&seat, &qh, ());
    device.set_selection(Some(&source));

    let mut owner = Owner { snapshot: Arc::new(snapshot), cancelled: false };
    queue.roundtrip(&mut owner)?;

    std::thread::Builder::new().name("clipboard-restore".into()).spawn(move || {
        while !owner.cancelled {
            if let Err(e) = queue.blocking_dispatch(&mut owner) {
                tracing::debug!("Clipboard restore owner exiting: {}", e);
                break;
            }
        }
        source.destroy();
        device.destroy();
        manager.destroy();
        let _ = queue.flush();
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_send_request_is_served_the_bytes_of_exactly_that_type() {
        let snap: Snapshot = vec![
            ("text/uri-list".into(), b"file:///tmp/a".to_vec()),
            ("text/plain".into(), b"/tmp/a".to_vec()),
        ];
        assert_eq!(lookup(&snap, "text/plain"), Some(&b"/tmp/a"[..]));
        assert_eq!(lookup(&snap, "text/uri-list"), Some(&b"file:///tmp/a"[..]));
        assert_eq!(lookup(&snap, "image/png"), None);
    }
}
