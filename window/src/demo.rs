//! `demo <parte do título>`: origem e espelho nesta mesma máquina, sem rede nem agente. Só para desenvolvimento.
use std::{
    io::{self, copy},
    process::{Command, Stdio},
    thread,
};
use windows::{
    Win32::{Foundation::*, UI::WindowsAndMessaging::*},
    core::BOOL,
};

fn find(part: &str) -> Option<HWND> {
    struct Search<'a>(&'a str, Option<HWND>);
    unsafe extern "system" fn each(hwnd: HWND, data: LPARAM) -> BOOL {
        // SAFETY: `data` é a `Search` viva durante o EnumWindows.
        let search = unsafe { &mut *(data.0 as *mut Search) };
        let mut title = [0u16; 256];
        // SAFETY: buffer local.
        let length = unsafe { GetWindowTextW(hwnd, &mut title) } as usize;
        let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
        if visible && length > 0 && String::from_utf16_lossy(&title[..length]).contains(search.0) {
            search.1 = Some(hwnd);
            return false.into();
        }
        true.into()
    }
    let mut search = Search(part, None);
    // SAFETY: a callback só usa `search` durante a chamada; parar cedo devolve erro, que não importa.
    let _ = unsafe { EnumWindows(Some(each), LPARAM(&mut search as *mut Search as isize)) };
    search.1
}

pub fn run(part: &str) -> io::Result<()> {
    let window = find(part).ok_or_else(|| io::Error::other(format!("no window with \"{part}\" in the title")))?;
    let exe = std::env::current_exe()?;
    let mut share = Command::new(&exe)
        .args(["share", &(window.0 as isize).to_string(), "demo"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    // Como o agente faz: o espelho roda sem os direitos de administrador.
    let mut view = mousex_native::spawn_standard(&exe, "view")?;
    let (Some(mut a_in), Some(mut a_out)) = (share.stdin.take(), share.stdout.take()) else { return Ok(()) };
    let (Some(mut b_in), Some(mut b_out)) = (view.stdin.take(), view.stdout.take()) else { return Ok(()) };
    let errors = view.stderr.take();
    thread::spawn(move || copy(&mut a_out, &mut b_in));
    thread::spawn(move || copy(&mut b_out, &mut a_in));
    if let Some(mut errors) = errors {
        copy(&mut errors, &mut io::stderr())?;
    }
    eprintln!("source: {}", share.wait()?);
    Ok(())
}
