//! Com o mouse "capturado" por um hook, como quando o cursor está em outro computador: a entrada injetada com a
//! marca do MouseX chega à janela? E os deslocamentos físicos continuam certos, inclusive com o cursor na borda?
//! O físico é simulado com outra marca e engolido aqui, antes de chegar ao hook do agente que estiver rodando.
use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc, Mutex,
    },
    time::{Duration, Instant},
};
use windows::{
    core::{w, Result},
    Win32::{
        Foundation::*,
        System::{LibraryLoader::GetModuleHandleW, SystemInformation::GetTickCount, Threading::GetCurrentThreadId},
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};

const OWN: usize = 0x4d58524d; // INPUT_MARKER do MouseX: o agente real ignora
const PHYSICAL: usize = 0x5350494b;
static SEEN: Mutex<Vec<(i32, i32)>> = Mutex::new(Vec::new());
static THREAD: AtomicU32 = AtomicU32::new(0);
const W: i32 = 500;
const H: i32 = 300;

fn cursor() -> POINT {
    let mut p = POINT::default();
    // SAFETY: ponteiro local.
    let _ = unsafe { GetCursorPos(&mut p) };
    p
}

unsafe extern "system" fn hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let m = &*(l.0 as *const MSLLHOOKSTRUCT);
        if m.dwExtraInfo == PHYSICAL {
            let c = cursor();
            SEEN.lock().unwrap().push((m.pt.x - c.x, m.pt.y - c.y));
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, w, l)
}

fn mouse(dx: i32, dy: i32, flags: MOUSE_EVENT_FLAGS, extra: usize) {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: 0, dwFlags: flags, time: 0, dwExtraInfo: extra } },
    };
    // SAFETY: estrutura completa e tamanho correto.
    unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
}

fn key(scan: u16, up: bool) {
    let flags = if up { KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP } else { KEYEVENTF_SCANCODE };
    let ki = KEYBDINPUT { wVk: VIRTUAL_KEY(0), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: OWN };
    // SAFETY: como acima.
    unsafe { SendInput(&[INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } }], size_of::<INPUT>() as i32) };
}

struct Desk {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Desk {
    fn new() -> Self {
        // SAFETY: sem ponteiros.
        let m = |i| unsafe { GetSystemMetrics(i) };
        Self { x: m(SM_XVIRTUALSCREEN), y: m(SM_YVIRTUALSCREEN), w: m(SM_CXVIRTUALSCREEN), h: m(SM_CYVIRTUALSCREEN) }
    }
    /// Movimento absoluto injetado pelo MouseX.
    fn go(&self, x: i32, y: i32) {
        let to = |v: i32, origin: i32, size: i32| (((v - origin) as i64 * 65536 + 32768) / size as i64) as i32;
        let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
        mouse(to(x, self.x, self.w), to(y, self.y, self.h), flags, OWN);
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Deslocamento que o hook viu para um movimento físico simulado, e se o cursor real ficou parado.
fn physical(dx: i32, dy: i32) -> (Option<(i32, i32)>, bool) {
    SEEN.lock().unwrap().clear();
    let before = cursor();
    mouse(dx, dy, MOUSEEVENTF_MOVE, PHYSICAL);
    std::thread::sleep(Duration::from_millis(15));
    let seen = SEEN.lock().unwrap().first().copied();
    (seen, cursor() == before)
}

fn class(h: HWND) -> String {
    let mut name = [0u16; 80];
    // SAFETY: buffer local.
    let n = unsafe { GetClassNameW(h, &mut name) };
    String::from_utf16_lossy(&name[..n as usize])
}

fn idle() -> u32 {
    let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: estrutura com tamanho preenchido.
    unsafe {
        let _ = GetLastInputInfo(&mut info);
        GetTickCount().wrapping_sub(info.dwTime)
    }
}

/// Processo à parte com a janela que recebe a entrada; escreve o que chegou.
pub fn target() -> Result<()> {
    unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        let (x, y) = (l.0 as i16, (l.0 >> 16) as i16);
        match m {
            WM_LBUTTONDOWN => println!("clique {x} {y}"),
            WM_LBUTTONUP => println!("soltou {x} {y}"),
            WM_CHAR => println!("letra {}", w.0 as u8 as char),
            WM_ACTIVATE => println!("{}", if w.0 & 0xffff != 0 { "ativa" } else { "desativa" }),
            WM_DESTROY => PostQuitMessage(0),
            _ => return DefWindowProcW(h, m, w, l),
        }
        DefWindowProcW(h, m, w, l)
    }
    // SAFETY: janela e laço de mensagens nesta thread.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None)?;
        let class = w!("MouseXAlvo");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            lpszClassName: class,
            ..Default::default()
        });
        let style = WS_EX_TOOLWINDOW;
        let h = CreateWindowExW(style, class, w!("alvo"), WS_POPUP, 0, 0, W, H, None, None, Some(instance.into()), None)?;
        SetWindowPos(h, Some(HWND_BOTTOM), 0, 0, W, H, SWP_NOACTIVATE | SWP_SHOWWINDOW)?;
        println!("janela {}", h.0 as isize);
        SetTimer(Some(h), 1, 60_000, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_TIMER && msg.hwnd == h && msg.wParam.0 == 1 {
                break; // nunca fica para trás se o teste cair
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

pub fn run() -> Result<()> {
    // SAFETY: sem ponteiros.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let start = Instant::now();
    while idle() < 3000 {
        if start.elapsed() > Duration::from_secs(40) {
            println!("PC em uso o tempo todo: teste não executado");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .arg("alvo")
        .stdout(Stdio::piped())
        .spawn()
        .expect("processo alvo");
    let (tx, lines) = mpsc::channel();
    let out = child.stdout.take().unwrap();
    std::thread::spawn(move || BufReader::new(out).lines().map_while(|l| l.ok()).for_each(|l| drop(tx.send(l))));
    let first = lines.recv_timeout(Duration::from_secs(3)).expect("janela alvo");
    let hwnd = HWND(first.trim_start_matches("janela ").parse::<isize>().unwrap() as _);

    let (ready, wait) = mpsc::channel();
    let pump = std::thread::spawn(move || {
        // SAFETY: hook e laço de mensagens na mesma thread; removido ao sair.
        unsafe {
            THREAD.store(GetCurrentThreadId(), Ordering::Relaxed);
            let handle = SetWindowsHookExW(WH_MOUSE_LL, Some(hook), None, 0).expect("hook");
            let _ = ready.send(());
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
            let _ = UnhookWindowsHookEx(handle);
        }
    });
    let _ = wait.recv();
    let (home, desk) = (cursor(), Desk::new());
    // SAFETY: consulta.
    let previous = unsafe { GetForegroundWindow() };
    println!("área de trabalho {},{} {}x{}", desk.x, desk.y, desk.w, desk.h);

    let (cx, cy) = (desk.x + desk.w / 2, desk.y + desk.h / 2);
    let (right, bottom) = (desk.x + desk.w - 1, desk.y + desk.h - 1);
    desk.go(cx, cy);
    for (name, x, y, dx, dy) in [
        ("borda esquerda", desk.x, cy, -40, 0),
        ("borda direita", right, cy, 40, 0),
        ("borda de cima", cx, desk.y, 0, -40),
        ("borda de baixo", cx, bottom, 0, 40),
    ] {
        desk.go(cx, cy);
        // A aceleração do ponteiro cresce nos primeiros eventos: aquece antes de tomar a referência.
        for _ in 0..4 {
            physical(dx, dy);
        }
        let (reference, _) = physical(dx, dy);
        desk.go(x, y);
        let at = cursor();
        let (seen, still) = physical(dx, dy);
        let near = |a: (i32, i32), b: (i32, i32)| (a.0 - b.0).abs() <= 2 && (a.1 - b.1).abs() <= 2;
        let ok = still && matches!((seen, reference), (Some(a), Some(b)) if near(a, b));
        println!("{} {name} em {},{}: centro {reference:?}, borda {seen:?}, cursor parado {still}", if ok { "OK  " } else { "FALHA" }, at.x, at.y);
    }

    // Janela no fundo: sobe sem ativar, como a origem faria, e o clique injetado a ativa.
    // SAFETY: janela do processo alvo; só posição e ordem.
    unsafe {
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags)?;
        for (x, y) in [(120, 90), (W - 20, H - 20), (30, 200)] {
            desk.go(x, y);
            let at = cursor();
            if child.try_wait().map_or(true, |status| status.is_some()) {
                println!("FALHA o processo alvo saiu: teste interrompido sem clicar");
                break;
            }
            if WindowFromPoint(at) != hwnd {
                println!("FALHA ponto {x},{y} (cursor {},{}) é de {:?}: sem clique", at.x, at.y, class(WindowFromPoint(at)));
                continue;
            }
            mouse(0, 0, MOUSEEVENTF_LEFTDOWN, OWN);
            mouse(0, 0, MOUSEEVENTF_LEFTUP, OWN);
            std::thread::sleep(Duration::from_millis(60));
            let front = GetForegroundWindow();
            println!("clique em {x},{y}: em primeiro plano {} ({:?})", front == hwnd, class(front));
            if front == hwnd {
                key(0x1E, false);
                key(0x1E, true);
                std::thread::sleep(Duration::from_millis(30));
            }
        }
        let _ = SetForegroundWindow(previous);
        desk.go(home.x, home.y);
        println!("foco devolvido: {}", GetForegroundWindow() == previous);
        let _ = PostThreadMessageW(THREAD.load(Ordering::Relaxed), WM_QUIT, WPARAM(0), LPARAM(0));
    }
    let _ = pump.join();
    let _ = child.kill();
    let _ = child.wait();
    println!("a janela recebeu: {}", lines.try_iter().collect::<Vec<_>>().join(", "));
    Ok(())
}
