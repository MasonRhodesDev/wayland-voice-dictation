use std::io::Write;
use std::os::fd::{AsFd, FromRawFd};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use wayland_client::{
    delegate_noop,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{wl_keyboard, wl_registry, wl_seat::WlSeat},
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};

const KEYMAP: &str = r#"xkb_keymap {
xkb_keycodes "paste" { minimum = 8; maximum = 255; <LCTL> = 37; <LFSH> = 50; <AB04> = 55; };
xkb_types "paste" {
    type "ONE_LEVEL" { modifiers = none; level_name[Level1] = "Any"; };
    type "TWO_LEVEL" {
        modifiers = Shift;
        map[Shift] = Level2;
        level_name[Level1] = "Base";
        level_name[Level2] = "Shift";
    };
};
xkb_compatibility "paste" {
    interpret Any+AnyOf(all) { action = SetMods(modifiers=modMapMods,clearLocks); };
};
xkb_symbols "paste" {
    key <LCTL> { [ Control_L ] };
    key <LFSH> { [ Shift_L ] };
    key <AB04> { [ v, V ] };
    modifier_map Control { <LCTL> };
    modifier_map Shift { <LFSH> };
};
};
"#;

const KEY_LEFT_CTRL: u32 = 29;
const KEY_LEFT_SHIFT: u32 = 42;
const KEY_V: u32 = 47;
const MOD_SHIFT: u32 = 1;
const MOD_CTRL: u32 = 4;

const KEYMAP_SETTLE: Duration = Duration::from_millis(100);
const KEY_INTERVAL: Duration = Duration::from_millis(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Press(u32),
    Release(u32),
    Modifiers(u32),
}

fn paste_steps(terminal: bool) -> Vec<Step> {
    use Step::{Modifiers, Press, Release};
    let held: &[(u32, u32)] = if terminal {
        &[(KEY_LEFT_CTRL, MOD_CTRL), (KEY_LEFT_SHIFT, MOD_SHIFT)]
    } else {
        &[(KEY_LEFT_CTRL, MOD_CTRL)]
    };
    let mut steps: Vec<Step> = held.iter().map(|&(key, _)| Press(key)).collect();
    steps.push(Modifiers(held.iter().map(|&(_, modifier)| modifier).sum()));
    steps.extend([Press(KEY_V), Release(KEY_V)]);
    steps.extend(held.iter().rev().map(|&(key, _)| Release(key)));
    steps.push(Modifiers(0));
    steps
}

pub(super) fn availability() -> String {
    let supported = Connection::connect_to_env().map_err(anyhow::Error::from).and_then(|conn| {
        let (globals, _queue) = registry_queue_init::<Client>(&conn)?;
        let manager = ZwpVirtualKeyboardManagerV1::interface().name;
        Ok(globals.contents().with_list(|list| list.iter().any(|g| g.interface == manager)))
    });
    match supported {
        Ok(true) => "virtual keyboard supported".to_string(),
        Ok(false) => "virtual keyboard UNSUPPORTED".to_string(),
        Err(e) => format!("virtual keyboard check failed: {e}"),
    }
}

struct Client;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Client {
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

delegate_noop!(Client: ignore WlSeat);
delegate_noop!(Client: ZwpVirtualKeyboardManagerV1);
delegate_noop!(Client: ZwpVirtualKeyboardV1);

fn keymap_file() -> Result<std::fs::File> {
    let fd = unsafe { libc::memfd_create(c"paste-keymap".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("cannot create the keymap file");
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    file.write_all(KEYMAP.as_bytes())?;
    file.write_all(&[0])?;
    Ok(file)
}

pub(super) struct Keyboard {
    queue: EventQueue<Client>,
    keyboard: ZwpVirtualKeyboardV1,
}

impl Keyboard {
    pub(super) fn open() -> Result<Self> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<Client>(&conn)?;
        let qh = queue.handle();
        let seat: WlSeat = globals.bind(&qh, 1..=4, ())?;
        let manager: ZwpVirtualKeyboardManagerV1 = globals
            .bind(&qh, 1..=1, ())
            .context("the compositor does not support virtual keyboards")?;
        let keyboard = manager.create_virtual_keyboard(&seat, &qh, ());
        let keymap = keymap_file()?;
        let size = u32::try_from(KEYMAP.len() + 1)?;
        keyboard.keymap(wl_keyboard::KeymapFormat::XkbV1.into(), keymap.as_fd(), size);
        queue.roundtrip(&mut Client).context("the compositor refused the virtual keyboard")?;
        std::thread::sleep(KEYMAP_SETTLE);
        Ok(Self { queue, keyboard })
    }

    pub(super) fn press_paste(mut self, terminal: bool) -> Result<()> {
        let started = Instant::now();
        for step in paste_steps(terminal) {
            let time = started.elapsed().as_millis() as u32;
            match step {
                Step::Press(key) => {
                    self.keyboard.key(time, key, wl_keyboard::KeyState::Pressed.into());
                }
                Step::Release(key) => {
                    self.keyboard.key(time, key, wl_keyboard::KeyState::Released.into());
                }
                Step::Modifiers(depressed) => self.keyboard.modifiers(depressed, 0, 0, 0),
            }
            self.queue.flush()?;
            std::thread::sleep(KEY_INTERVAL);
        }
        self.keyboard.destroy();
        self.queue.roundtrip(&mut Client)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Step::{Modifiers, Press, Release};
    use super::*;

    #[test]
    fn the_paste_shortcut_holds_ctrl_and_adds_shift_in_terminals() {
        assert_eq!(
            paste_steps(false),
            [
                Press(KEY_LEFT_CTRL),
                Modifiers(MOD_CTRL),
                Press(KEY_V),
                Release(KEY_V),
                Release(KEY_LEFT_CTRL),
                Modifiers(0),
            ]
        );
        assert_eq!(
            paste_steps(true),
            [
                Press(KEY_LEFT_CTRL),
                Press(KEY_LEFT_SHIFT),
                Modifiers(MOD_CTRL | MOD_SHIFT),
                Press(KEY_V),
                Release(KEY_V),
                Release(KEY_LEFT_SHIFT),
                Release(KEY_LEFT_CTRL),
                Modifiers(0),
            ]
        );
    }
}
