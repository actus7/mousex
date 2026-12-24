//! Janela ativa e os espelhos do `mousex-window` (janelas de outro computador mostradas aqui).
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetAncestor, GetClassNameW, GetForegroundWindow, PostMessageW, GA_ROOTOWNER, WM_APP,
};

/// Classe e mensagem combinadas com `window/src/view.rs`.
const MIRROR_CLASS: &str = "MouseXMirror";
const WM_GIVE_BACK: u32 = WM_APP + 1;

/// Janela principal do aplicativo ativo (um diálogo dele conta como ela).
pub fn active_window() -> Option<isize> {
    // SAFETY: consultas sem ponteiros.
    let window = unsafe { GetAncestor(GetForegroundWindow(), GA_ROOTOWNER) };
    (!window.is_null()).then_some(window as isize)
}

/// Se `window` é um espelho, pede para devolvê-la e responde `true`.
pub fn give_back_mirror(window: isize) -> bool {
    let mut name = [0u16; 32];
    // SAFETY: buffer local; a mensagem não leva ponteiros.
    unsafe {
        let length = GetClassNameW(window as _, name.as_mut_ptr(), name.len() as i32).max(0) as usize;
        String::from_utf16_lossy(&name[..length]) == MIRROR_CLASS && PostMessageW(window as _, WM_GIVE_BACK, 0, 0) != 0
    }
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
