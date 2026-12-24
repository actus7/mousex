//! Processo auxiliar do agente para levar uma janela a outro computador. `share` roda na origem (captura a janela
//! e aplica a entrada nela) e `view` no destino (mostra o espelho). Falam `mousex_core::window` por stdin/stdout, e
//! o agente repassa os bytes pela rede. Separado do agente: um travamento de vídeo não derruba teclado e mouse.
#![windows_subsystem = "windows"]

#[cfg(windows)]
mod demo;
mod geometry;
#[cfg(windows)]
mod media;
#[cfg(windows)]
mod share;
#[cfg(windows)]
mod view;

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let _ = mousex_native::init_dpi_awareness();
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["share", window, machine] => match window.parse() {
            Ok(window) => share::run(window, machine),
            Err(_) => Err(std::io::Error::other("invalid window")),
        },
        ["view"] => view::run(),
        ["demo", window] => demo::run(window),
        _ => Err(std::io::Error::other("this program is started by mousex-agent")),
    };
    if let Err(error) = result {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("moving windows between computers is only available on Windows for now");
    std::process::exit(1);
}
