//! Linux 全局键鼠捕获（evdev，内核层）。
//!
//! Windows 用 tao 的 DeviceEvent，macOS 用 CGEventTap；Wayland 下均不可用，
//! 因此直接读取 /dev/input 事件设备，映射为浏览器 KeyboardEvent.code 后
//! 通过 `pet-input` 事件发给前端。前端 main.ts 在桌宠失焦时仍处理全局按键。
//!
//! 诊断：运行状态写入 <app_config_dir>/pet-input.log（可用 `cat` 查看）。

use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::fd::AsRawFd,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use evdev::{Device, EventType, Key, RelativeAxisType};
use tauri::{AppHandle, Manager};

use super::PetAction;

static RUNNING: AtomicBool = AtomicBool::new(false);

/// 启动后台监听线程（幂等）。
pub fn start(app: AppHandle) {
    if RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    let log_path = app
        .path()
        .app_config_dir()
        .ok()
        .map(|dir| dir.join("pet-input.log"));
    thread::spawn(move || listen(app, log_path));
}

/// 请求后台线程停止（进程退出时调用）。
pub fn stop() {
    RUNNING.store(false, Ordering::Release);
}

fn log_line(log_path: &Option<PathBuf>, line: &str) {
    eprintln!("[pet-input] {line}");
    if let Some(path) = log_path {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let _ = writeln!(file, "{secs} {line}");
        }
    }
}

/// 键盘识别：任一常见键存在即视为键盘。
/// 原实现要求 KEY_A 与 KEY_SPACE 同时存在，部分键盘/虚拟设备不会同时上报，
/// 导致被跳过，这是"打字无映射"的直接原因之一。
fn is_keyboard(device: &Device) -> bool {
    device.supported_keys().is_some_and(|keys| {
        keys.contains(Key::KEY_A)
            || keys.contains(Key::KEY_Q)
            || keys.contains(Key::KEY_ENTER)
            || keys.contains(Key::KEY_SPACE)
    })
}

/// 鼠标识别：任一相对位移轴存在即可。
fn is_mouse(device: &Device) -> bool {
    device.supported_relative_axes().is_some_and(|axes| {
        axes.contains(RelativeAxisType::REL_X) || axes.contains(RelativeAxisType::REL_Y)
    })
}

/// 枚举并分类输入设备，输出诊断信息。
fn discover(log_path: &Option<PathBuf>) -> (Vec<Device>, Vec<Device>) {
    let mut keyboards = Vec::new();
    let mut mice = Vec::new();
    let mut total = 0usize;
    for (_, device) in evdev::enumerate() {
        total += 1;
        let kb = is_keyboard(&device);
        let ms = is_mouse(&device);
        if kb || ms {
            // evdev 的 fetch_events() 默认阻塞；把 fd 设为 O_NONBLOCK，
            // 否则单线程会被第一个无事件设备挂起，导致其余键鼠全部读不到。
            unsafe {
                let fd = device.as_raw_fd();
                let flags = libc::fcntl(fd, libc::F_GETFL);
                if flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }
        }
        if kb {
            keyboards.push(device);
        } else if ms {
            mice.push(device);
        }
    }
    log_line(
        log_path,
        &format!(
            "enumerate: total={total} keyboards={} mice={}",
            keyboards.len(),
            mice.len()
        ),
    );
    (keyboards, mice)
}

fn listen(app: AppHandle, log_path: Option<PathBuf>) {
    log_line(&log_path, "listener started");
    let (mut keyboards, mut mice) = discover(&log_path);
    if keyboards.is_empty() && mice.is_empty() {
        log_line(
            &log_path,
            "NO INPUT DEVICES: check `ls -l /dev/input/event*` (need root:input readable); \
             then `sudo usermod -aG input $USER` and LOG OUT/IN (or reboot).",
        );
    }

    let mut mouse_delta = (0.0_f64, 0.0_f64);
    let mut last_mouse: Option<Instant> = None;
    let mut next_rescan = Instant::now() + Duration::from_secs(5);
    let mut key_count = 0u64;
    let mut mouse_count = 0u64;
    let mut poll_errors = 0u32;
    let mut last_stats = Instant::now();

    while RUNNING.load(Ordering::Acquire) {
        // 定期重新枚举：覆盖设备热插拔，以及"先启动程序、后获得 input 组权限"的情况。
        if Instant::now() >= next_rescan {
            let (kb, ms) = discover(&log_path);
            keyboards = kb;
            mice = ms;
            next_rescan = Instant::now() + Duration::from_secs(5);
        }

        for device in &mut keyboards {
            let events = match device.fetch_events() {
                Ok(events) => events,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(_) => {
                    poll_errors += 1;
                    continue;
                }
            };
            for event in events {
                if event.event_type() != EventType::KEY {
                    continue;
                }
                // value: 0=up, 1=down, 2=repeat；忽略 repeat 以对齐浏览器 keydown 语义。
                if event.value() != 0 && event.value() != 1 {
                    continue;
                }
                let Some(code) = key_code(event.code()) else {
                    continue;
                };
                key_count += 1;
                PetAction::Key {
                    code: code.to_string(),
                    down: event.value() == 1,
                }
                .emit(&app);
            }
        }

        for device in &mut mice {
            let events = match device.fetch_events() {
                Ok(events) => events,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(_) => {
                    poll_errors += 1;
                    continue;
                }
            };
            for event in events {
                match event.event_type() {
                    EventType::RELATIVE => {
                        let value = event.value() as f64;
                        match RelativeAxisType(event.code()) {
                            RelativeAxisType::REL_X => mouse_delta.0 += value,
                            RelativeAxisType::REL_Y => mouse_delta.1 += value,
                            _ => {}
                        }
                        mouse_count += 1;
                    }
                    EventType::KEY => {
                        // 鼠标按键：仅用于唤醒/记录活动。
                        mouse_count += 1;
                        PetAction::Activity.emit(&app);
                    }
                    _ => {}
                }
            }
        }

        let now = Instant::now();
        if last_mouse.is_none_or(|last| now.duration_since(last) >= Duration::from_millis(16))
            && (mouse_delta.0 != 0.0 || mouse_delta.1 != 0.0)
        {
            let (dx, dy) = std::mem::take(&mut mouse_delta);
            PetAction::Mouse { dx, dy }.emit(&app);
            last_mouse = Some(now);
        }

        if now.duration_since(last_stats) >= Duration::from_secs(10) {
            log_line(
                &log_path,
                &format!(
                    "stats: keys={key_count} mouse_events={mouse_count} poll_errors={poll_errors}"
                ),
            );
            last_stats = now;
        }

        thread::sleep(Duration::from_millis(8));
    }
    log_line(&log_path, "listener stopped");
}

/// Linux evdev keycode -> 浏览器 KeyboardEvent.code。
fn key_code(code: u16) -> Option<&'static str> {
    let code = match Key(code) {
        Key::KEY_A => "KeyA",
        Key::KEY_B => "KeyB",
        Key::KEY_C => "KeyC",
        Key::KEY_D => "KeyD",
        Key::KEY_E => "KeyE",
        Key::KEY_F => "KeyF",
        Key::KEY_G => "KeyG",
        Key::KEY_H => "KeyH",
        Key::KEY_I => "KeyI",
        Key::KEY_J => "KeyJ",
        Key::KEY_K => "KeyK",
        Key::KEY_L => "KeyL",
        Key::KEY_M => "KeyM",
        Key::KEY_N => "KeyN",
        Key::KEY_O => "KeyO",
        Key::KEY_P => "KeyP",
        Key::KEY_Q => "KeyQ",
        Key::KEY_R => "KeyR",
        Key::KEY_S => "KeyS",
        Key::KEY_T => "KeyT",
        Key::KEY_U => "KeyU",
        Key::KEY_V => "KeyV",
        Key::KEY_W => "KeyW",
        Key::KEY_X => "KeyX",
        Key::KEY_Y => "KeyY",
        Key::KEY_Z => "KeyZ",
        Key::KEY_0 => "Digit0",
        Key::KEY_1 => "Digit1",
        Key::KEY_2 => "Digit2",
        Key::KEY_3 => "Digit3",
        Key::KEY_4 => "Digit4",
        Key::KEY_5 => "Digit5",
        Key::KEY_6 => "Digit6",
        Key::KEY_7 => "Digit7",
        Key::KEY_8 => "Digit8",
        Key::KEY_9 => "Digit9",
        Key::KEY_ESC => "Escape",
        Key::KEY_ENTER => "Enter",
        Key::KEY_SPACE => "Space",
        Key::KEY_TAB => "Tab",
        Key::KEY_BACKSPACE => "Backspace",
        Key::KEY_DELETE => "Delete",
        Key::KEY_INSERT => "Insert",
        Key::KEY_HOME => "Home",
        Key::KEY_END => "End",
        Key::KEY_PAGEUP => "PageUp",
        Key::KEY_PAGEDOWN => "PageDown",
        Key::KEY_MINUS => "Minus",
        Key::KEY_EQUAL => "Equal",
        Key::KEY_LEFTBRACE => "BracketLeft",
        Key::KEY_RIGHTBRACE => "BracketRight",
        Key::KEY_SEMICOLON => "Semicolon",
        Key::KEY_APOSTROPHE => "Quote",
        Key::KEY_COMMA => "Comma",
        Key::KEY_DOT => "Period",
        Key::KEY_SLASH => "Slash",
        Key::KEY_BACKSLASH => "Backslash",
        Key::KEY_GRAVE => "Backquote",
        Key::KEY_LEFTSHIFT => "ShiftLeft",
        Key::KEY_RIGHTSHIFT => "ShiftRight",
        Key::KEY_LEFTCTRL => "ControlLeft",
        Key::KEY_RIGHTCTRL => "ControlRight",
        Key::KEY_LEFTALT => "AltLeft",
        Key::KEY_RIGHTALT => "AltRight",
        Key::KEY_LEFTMETA => "MetaLeft",
        Key::KEY_RIGHTMETA => "MetaRight",
        Key::KEY_CAPSLOCK => "CapsLock",
        Key::KEY_NUMLOCK => "NumLock",
        Key::KEY_SCROLLLOCK => "ScrollLock",
        Key::KEY_UP => "ArrowUp",
        Key::KEY_DOWN => "ArrowDown",
        Key::KEY_LEFT => "ArrowLeft",
        Key::KEY_RIGHT => "ArrowRight",
        Key::KEY_F1 => "F1",
        Key::KEY_F2 => "F2",
        Key::KEY_F3 => "F3",
        Key::KEY_F4 => "F4",
        Key::KEY_F5 => "F5",
        Key::KEY_F6 => "F6",
        Key::KEY_F7 => "F7",
        Key::KEY_F8 => "F8",
        Key::KEY_F9 => "F9",
        Key::KEY_F10 => "F10",
        Key::KEY_F11 => "F11",
        Key::KEY_F12 => "F12",
        Key::KEY_KP0 => "Numpad0",
        Key::KEY_KP1 => "Numpad1",
        Key::KEY_KP2 => "Numpad2",
        Key::KEY_KP3 => "Numpad3",
        Key::KEY_KP4 => "Numpad4",
        Key::KEY_KP5 => "Numpad5",
        Key::KEY_KP6 => "Numpad6",
        Key::KEY_KP7 => "Numpad7",
        Key::KEY_KP8 => "Numpad8",
        Key::KEY_KP9 => "Numpad9",
        Key::KEY_KPENTER => "NumpadEnter",
        Key::KEY_KPSLASH => "NumpadDivide",
        Key::KEY_KPASTERISK => "NumpadMultiply",
        Key::KEY_KPMINUS => "NumpadSubtract",
        Key::KEY_KPPLUS => "NumpadAdd",
        Key::KEY_KPDOT => "NumpadDecimal",
        _ => return None,
    };
    Some(code)
}
