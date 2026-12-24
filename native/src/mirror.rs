//! Janela ativa e os espelhos do `mousex-window` (janelas de outro computador mostradas aqui).
use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowW, GetAncestor, GetClassNameW, GetForegroundWindow, PostMessageW, GA_ROOTOWNER, WM_APP,
};

/// Classe e mensagem combinadas com `window/src/view.rs`.
const MIRROR_CLASS: &str = "MouseXMirror";
const WM_GIVE_BACK: u32 = WM_APP + 1;
const WM_IN_USE: u32 = WM_APP + 3;

fn is_mirror(window: HWND) -> bool {
    let mut name = [0u16; 32];
    // SAFETY: buffer local.
    let length = unsafe { GetClassNameW(window, name.as_mut_ptr(), name.len() as i32) }.max(0) as usize;
    String::from_utf16_lossy(&name[..length]) == MIRROR_CLASS
}

/// O cursor chegou a este computador (`true`) ou foi para outro: os espelhos daqui só mandam na janela real
/// enquanto estão em uso. Um clique local também os põe em uso.
pub fn mirrors_in_use(in_use: bool) {
    unsafe extern "system" fn each(window: HWND, in_use: LPARAM) -> i32 {
        if is_mirror(window) {
            // SAFETY: mensagem sem ponteiros.
            unsafe { PostMessageW(window, WM_IN_USE, in_use as usize, 0) };
        }
        1
    }
    // SAFETY: callback sem estado; o valor vai por cópia.
    unsafe { EnumWindows(Some(each), in_use as LPARAM) };
}

/// Janela principal do aplicativo ativo (um diálogo dele conta como ela).
pub fn active_window() -> Option<isize> {
    // SAFETY: consultas sem ponteiros.
    let window = unsafe { GetAncestor(GetForegroundWindow(), GA_ROOTOWNER) };
    (!window.is_null()).then_some(window as isize)
}

/// Se `window` é um espelho, pede para devolvê-la e responde `true`.
pub fn give_back_mirror(window: isize) -> bool {
    // SAFETY: mensagem sem ponteiros.
    is_mirror(window as HWND) && unsafe { PostMessageW(window as HWND, WM_GIVE_BACK, 0, 0) } != 0
}

/// Janela principal pela classe ou pelo título exatos.
pub fn find_window(class: Option<&str>, title: Option<&str>) -> Option<isize> {
    let wide = |text: Option<&str>| text.map(|t| t.encode_utf16().chain(Some(0)).collect::<Vec<u16>>());
    let (class, title) = (wide(class), wide(title));
    let pointer = |text: &Option<Vec<u16>>| text.as_ref().map_or(std::ptr::null(), |t| t.as_ptr());
    // SAFETY: textos terminados em NUL e vivos durante a chamada.
    let window = unsafe { FindWindowW(pointer(&class), pointer(&title)) };
    (!window.is_null()).then_some(window as isize)
}
