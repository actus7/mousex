//! Teste de viabilidade (etapa 0) de levar janelas entre computadores. Descartável.
#[cfg(windows)]
mod input;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(windows)]
mod video;

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let number = |i: usize, default: u32| args.get(i).and_then(|a| a.parse().ok()).unwrap_or(default);
    let result = match args.first().map(String::as_str) {
        Some("video") => {
            video::run(number(1, 1600), number(2, 1000), number(3, 8), args.iter().any(|a| a == "software"))
        }
        Some("entrada") => input::run(),
        Some("alvo") => input::target(),
        _ => {
            eprintln!("uso: mousex-window-spike video [largura] [altura] [segundos] [software] | entrada");
            return;
        }
    };
    if let Err(error) = result {
        eprintln!("falhou: {error}");
        std::process::exit(1);
    }
}

#[cfg(target_os = "macos")]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["mac-pai", child] => mac::parent(child),
        ["mac-filho"] => {
            if let Err(error) = mac::child() {
                println!("falhou: {error}");
            }
        }
        _ => eprintln!("uso: ./rodar-no-mac.sh"),
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn main() {}
