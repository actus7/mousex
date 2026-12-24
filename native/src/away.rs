//! Janela que está sendo usada em outro computador: invisível aqui, mas ainda desenhando. Mandá-la para trás das
//! outras não serve: Chrome, Electron e outros param de desenhar quando ficam cobertos, e o espelho congela.
//! O estado de antes fica numa propriedade da própria janela, para devolvê-la mesmo se quem a escondeu cair.
use windows_sys::{
    w,
    Win32::{
        Foundation::{HWND, LPARAM},
        UI::WindowsAndMessaging::{
            EnumWindows, GetPropW, GetWindowLongPtrW, RemovePropW, SetLayeredWindowAttributes, SetPropW,
            SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, HWND_NOTOPMOST, HWND_TOPMOST, LWA_ALPHA, SWP_ASYNCWINDOWPOS,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, WS_EX_LAYERED, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
        },
    },
};

const MARK: *const u16 = w!("MouseXAway");
/// Quase transparente: com zero o Windows a trataria como ausente e o clique do espelho não a alcançaria.
const INVISIBLE: u8 = 1;
/// Bit sempre ligado na marca, para ela nunca ser zero (que quer dizer "sem marca").
const MARKED: usize = 1 << 31;

fn order(window: HWND, after: HWND) {
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
    // SAFETY: só muda a ordem das janelas; assíncrono para não esperar um aplicativo travado.
    unsafe { SetWindowPos(window, after, 0, 0, 0, 0, flags) };
}

/// Esconde a janela. `clickable`: recebe o clique injetado pelo espelho; senão, o mouse daqui passa por ela.
/// `false` se o aplicativo já controla a própria transparência: aí ela não é tocada.
pub fn hide_window(window: isize, clickable: bool) -> bool {
    let window = window as HWND;
    // SAFETY: estilos e propriedade de uma janela, sem ponteiros além de textos estáticos.
    unsafe {
        let style = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32;
        if !is_away(window as isize) {
            if style & WS_EX_LAYERED != 0 {
                return false;
            }
            let before = (style & (WS_EX_TRANSPARENT | WS_EX_TOPMOST)) as usize;
            if SetPropW(window, MARK, (MARKED | before) as _) == 0 {
                return false;
            }
        }
        let style = style | WS_EX_LAYERED;
        let style = if clickable { style & !WS_EX_TRANSPARENT } else { style | WS_EX_TRANSPARENT };
        SetWindowLongPtrW(window, GWL_EXSTYLE, style as isize);
        if SetLayeredWindowAttributes(window, 0, INVISIBLE, LWA_ALPHA) == 0 {
            show_window(window as isize);
            return false;
        }
        // Por cima de todas: coberta, ela pararia de desenhar.
        order(window, HWND_TOPMOST);
    }
    true
}

/// A janela está em uso em outro computador (invisível aqui)?
pub fn is_away(window: isize) -> bool {
    // SAFETY: consulta com texto estático.
    !unsafe { GetPropW(window as HWND, MARK) }.is_null()
}

/// Desfaz `hide_window`; numa janela que não foi escondida, não faz nada.
pub fn show_window(window: isize) {
    let window = window as HWND;
    // SAFETY: como acima.
    unsafe {
        let mark = RemovePropW(window, MARK) as usize;
        if mark & MARKED == 0 {
            return;
        }
        SetLayeredWindowAttributes(window, 0, u8::MAX, LWA_ALPHA);
        let style = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32 & !(WS_EX_LAYERED | WS_EX_TRANSPARENT);
        SetWindowLongPtrW(window, GWL_EXSTYLE, (style | mark as u32 & WS_EX_TRANSPARENT) as isize);
        if mark as u32 & WS_EX_TOPMOST == 0 {
            order(window, HWND_NOTOPMOST);
        }
    }
}

/// Mostra de novo toda janela que ficou escondida por um processo que caiu.
pub fn show_all_windows() {
    unsafe extern "system" fn each(window: HWND, _: LPARAM) -> i32 {
        show_window(window as isize);
        1
    }
    // SAFETY: callback sem estado.
    unsafe { EnumWindows(Some(each), 0) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, GetLayeredWindowAttributes, WS_POPUP,
    };

    fn window(style: u32) -> HWND {
        // SAFETY: classe do sistema, sem pai nem dados; nunca é mostrada.
        let window = unsafe {
            let none = std::ptr::null_mut();
            CreateWindowExW(style, w!("STATIC"), w!("teste"), WS_POPUP, 0, 0, 10, 10, none, none, none, none)
        };
        assert!(!window.is_null());
        window
    }

    fn style(window: HWND) -> u32 {
        // SAFETY: consulta sem ponteiros.
        unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) as u32 & (WS_EX_LAYERED | WS_EX_TRANSPARENT) }
    }

    fn marked(window: HWND) -> bool {
        is_away(window as isize)
    }

    #[test]
    fn janela_escondida_volta_como_era_mesmo_por_outro_caminho() {
        for before in [0, WS_EX_TRANSPARENT] {
            let window = window(before);
            assert!(hide_window(window as isize, false));
            assert!(hide_window(window as isize, true), "troca entre em uso e fora de uso");
            assert_eq!((style(window), marked(window)), (WS_EX_LAYERED, true), "em uso recebe o clique");
            let mut alpha = 0;
            // SAFETY: ponteiro local; os outros são opcionais.
            unsafe { GetLayeredWindowAttributes(window, std::ptr::null_mut(), &mut alpha, std::ptr::null_mut()) };
            assert_eq!(alpha, INVISIBLE);
            assert!(hide_window(window as isize, false));
            assert_eq!(style(window), WS_EX_LAYERED | WS_EX_TRANSPARENT);
            // Como o agente faz ao iniciar, depois de uma queda.
            show_all_windows();
            assert_eq!((style(window), marked(window)), (before, false));
            // SAFETY: janela criada por este teste.
            unsafe { DestroyWindow(window) };
        }
    }

    #[test]
    fn janela_que_ja_controla_a_propria_transparencia_nao_e_tocada() {
        let window = window(WS_EX_LAYERED);
        assert!(!hide_window(window as isize, false));
        show_window(window as isize);
        assert_eq!((style(window), marked(window)), (WS_EX_LAYERED, false));
        // SAFETY: janela criada por este teste.
        unsafe { DestroyWindow(window) };
    }
}
