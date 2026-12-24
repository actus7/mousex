//! Destino: a janela "espelho". Mostra o vídeo que chega e devolve mouse, teclado, tamanho, Devolver e X.
use crate::{
    geometry::{Area, fit, to_image},
    media::{self, Converter, Decoder, Gpu, Picture, failed},
};
use mousex_core::{
    i18n, keymap,
    window::{Frame, FromMirror, FromSource, Video, read_frame, write_message},
};
use std::{
    io::{self, BufReader, BufWriter},
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicI32, AtomicIsize, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender},
    },
    thread,
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{Direct3D11::ID3D11Texture2D, Dxgi::Common::*, Dxgi::*, Gdi::*},
        System::LibraryLoader::GetModuleHandleW,
        UI::{HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::{HSTRING, Interface, PCWSTR, w},
};

/// Classe da janela: é por ela que o agente reconhece um espelho e o devolve pelo atalho.
const CLASS: PCWSTR = w!("MouseXMirror");
const VIDEO_CLASS: PCWSTR = w!("MouseXMirrorVideo");
/// O agente pede para devolver (atalho com o espelho em foco).
const WM_GIVE_BACK: u32 = WM_APP + 1;
/// A origem encerrou ou a ligação caiu.
const WM_FINISHED: u32 = WM_APP + 2;
/// O cursor chegou a este computador ou foi para outro.
const WM_IN_USE: u32 = WM_APP + 3;
/// Quadros à espera do decodificador; com a fila cheia a leitura para e o atraso volta até a origem.
const QUEUE: usize = 8;
const GIVE_BACK_ID: usize = 1;
/// Altura da faixa do botão Devolver, a 96 DPI.
const STRIP: i32 = 34;
const WINDOWS_KEYS: [u16; 2] = [0xE3, 0xE7];

enum Render {
    Video(Video),
    /// O espelho mudou de tamanho: redesenhar a última imagem.
    Resized,
}

/// Um espelho por processo: o procedimento da janela alcança o estado por aqui.
struct Shared {
    out: Sender<FromMirror>,
    render: SyncSender<Render>,
    /// Janela ativa aqui, e cursor (ou clique) neste computador: só com os dois o espelho manda na janela real.
    active: AtomicBool,
    in_use: AtomicBool,
    focused: AtomicBool,
    top: AtomicIsize,
    video: AtomicIsize,
    button: AtomicIsize,
    /// Tamanho da imagem recebida, para converter o ponto do mouse.
    image: (AtomicI32, AtomicI32),
}

static SHARED: OnceLock<Shared> = OnceLock::new();

impl Shared {
    fn say(&self, message: FromMirror) {
        let _ = self.out.send(message);
    }
    /// Conta à origem quando o espelho passa a estar em uso ou deixa de estar.
    fn refocus(&self) {
        let focused = self.active.load(Ordering::Relaxed) && self.in_use.load(Ordering::Relaxed);
        if self.focused.swap(focused, Ordering::Relaxed) != focused {
            self.say(FromMirror::Focus(focused));
        }
    }
    fn image(&self) -> (i32, i32) {
        (self.image.0.load(Ordering::Relaxed), self.image.1.load(Ordering::Relaxed))
    }
    fn set_image(&self, width: u32, height: u32) {
        self.image.0.store(width as i32, Ordering::Relaxed);
        self.image.1.store(height as i32, Ordering::Relaxed);
    }
}

fn handle(raw: &AtomicIsize) -> HWND {
    HWND(raw.load(Ordering::Relaxed) as _)
}

fn client(window: HWND) -> (i32, i32) {
    let mut rect = RECT::default();
    // SAFETY: ponteiro local.
    let _ = unsafe { GetClientRect(window, &mut rect) };
    (rect.right, rect.bottom)
}

fn strip(window: HWND) -> i32 {
    // SAFETY: consulta sem ponteiros.
    STRIP * (unsafe { GetDpiForWindow(window) }.max(96) as i32) / 96
}

fn layout(shared: &Shared, top: HWND) {
    let ((width, height), strip) = (client(top), strip(top));
    let margin = strip / 8;
    // SAFETY: filhos criados por este processo.
    unsafe {
        let _ = MoveWindow(handle(&shared.button), margin, margin, strip * 4, strip - 2 * margin, true);
        let _ = MoveWindow(handle(&shared.video), 0, strip, width, (height - strip).max(1), true);
    }
    // Fila cheia: o próximo quadro já confere o tamanho.
    let _ = shared.render.try_send(Render::Resized);
}

/// Tamanho da área de vídeo depois que o usuário soltou a borda (ou maximizou): a janela real acompanha.
fn ask_resize(shared: &Shared) {
    let (width, height) = client(handle(&shared.video));
    if width > 1 && height > 1 && (width, height) != shared.image() {
        shared.say(FromMirror::Resize { width: width as u32, height: height as u32 });
    }
}

unsafe extern "system" fn top_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let Some(shared) = SHARED.get() else {
        // SAFETY: repasse padrão, antes de o estado existir.
        return unsafe { DefWindowProcW(window, message, w, l) };
    };
    match message {
        WM_SIZE => {
            layout(shared, window);
            if w.0 as u32 == SIZE_MAXIMIZED {
                ask_resize(shared);
            }
        }
        WM_EXITSIZEMOVE => ask_resize(shared),
        WM_ACTIVATE => {
            let active = w.0 & 0xffff != 0;
            shared.active.store(active, Ordering::Relaxed);
            if active {
                shared.in_use.store(true, Ordering::Relaxed);
            }
            shared.refocus();
            if active {
                // SAFETY: filho deste processo.
                let _ = unsafe { SetFocus(Some(handle(&shared.video))) };
            }
        }
        WM_COMMAND if w.0 & 0xffff == GIVE_BACK_ID => shared.say(FromMirror::Return),
        WM_GIVE_BACK => shared.say(FromMirror::Return),
        WM_IN_USE => {
            shared.in_use.store(w.0 != 0, Ordering::Relaxed);
            shared.refocus();
        }
        // O X é um pedido: o espelho só some quando a janela real fechar.
        WM_CLOSE => shared.say(FromMirror::Close),
        WM_DPICHANGED => {
            // SAFETY: nesta mensagem `l` aponta para o retângulo sugerido.
            unsafe {
                let r = &*(l.0 as *const RECT);
                let flags = SWP_NOZORDER | SWP_NOACTIVATE;
                let _ = SetWindowPos(window, None, r.left, r.top, r.right - r.left, r.bottom - r.top, flags);
            }
        }
        // SAFETY: janela deste processo.
        WM_FINISHED => drop(unsafe { DestroyWindow(window) }),
        // SAFETY: encerra o laço desta thread.
        WM_DESTROY => unsafe { PostQuitMessage(0) },
        // SAFETY: repasse padrão.
        _ => return unsafe { DefWindowProcW(window, message, w, l) },
    }
    LRESULT(0)
}

fn point(shared: &Shared, window: HWND, l: LPARAM) -> (i32, i32) {
    let at = (l.0 as i16 as i32, (l.0 >> 16) as i16 as i32);
    to_image(at, client(window), shared.image())
}

/// Tecla da mensagem do Windows em HID; a tecla Windows fica neste computador.
fn hid(l: LPARAM) -> Option<u16> {
    let (scancode, extended) = ((l.0 >> 16 & 0xff) as u16, l.0 >> 24 & 1 == 1);
    keymap::win_scancode_to_hid(scancode, extended).filter(|hid| !WINDOWS_KEYS.contains(hid))
}

unsafe extern "system" fn video_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let Some(shared) = SHARED.get() else {
        // SAFETY: repasse padrão, antes de o estado existir.
        return unsafe { DefWindowProcW(window, message, w, l) };
    };
    let button = |code: u8, down: bool| {
        // SAFETY: captura do mouse nesta thread: arrastando para fora, os eventos continuam chegando.
        unsafe {
            if down {
                SetCapture(window);
            } else if w.0 & 0x73 == 0 {
                let _ = ReleaseCapture();
            }
        }
        if down {
            shared.in_use.store(true, Ordering::Relaxed);
            shared.refocus();
        }
        let (x, y) = point(shared, window, l);
        shared.say(FromMirror::Button { button: code, down, x, y });
    };
    let side = || if w.0 >> 16 & 0xffff == 1 { 3 } else { 4 };
    let delta = (w.0 >> 16) as i16 as i32;
    match message {
        WM_MOUSEMOVE => {
            let (x, y) = point(shared, window, l);
            shared.say(FromMirror::Pointer { x, y });
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => button(0, true),
        WM_LBUTTONUP => button(0, false),
        WM_RBUTTONDOWN | WM_RBUTTONDBLCLK => button(1, true),
        WM_RBUTTONUP => button(1, false),
        WM_MBUTTONDOWN | WM_MBUTTONDBLCLK => button(2, true),
        WM_MBUTTONUP => button(2, false),
        WM_XBUTTONDOWN | WM_XBUTTONDBLCLK => button(side(), true),
        WM_XBUTTONUP => button(side(), false),
        WM_MOUSEWHEEL => shared.say(FromMirror::Wheel { dx: 0, dy: delta }),
        WM_MOUSEHWHEEL => shared.say(FromMirror::Wheel { dx: delta, dy: 0 }),
        // Alt+F4 fecha pelo mesmo caminho do X; se fosse repassado, a janela real receberia dois pedidos.
        // SAFETY: mensagem para a janela deste processo.
        WM_SYSKEYDOWN if w.0 == VK_F4.0 as usize => unsafe {
            let _ = PostMessageW(Some(handle(&shared.top)), WM_CLOSE, WPARAM(0), LPARAM(0));
        },
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            if let Some(hid) = hid(l) {
                shared.say(FromMirror::Key { hid, down: matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN) });
            }
        }
        // Alt sozinho abriria o menu do sistema do espelho.
        WM_SYSCHAR | WM_ERASEBKGND => return LRESULT(1),
        // SAFETY: repasse padrão.
        _ => return unsafe { DefWindowProcW(window, message, w, l) },
    }
    LRESULT(0)
}

/// Cria o espelho no monitor do cursor, do tamanho da janela real se couber.
fn create(caption: &str, image: (i32, i32)) -> windows::core::Result<HWND> {
    let Some(shared) = SHARED.get() else { return Err(E_UNEXPECTED.into()) };
    // SAFETY: classes e janelas desta thread; strings vivas durante as chamadas.
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let icon = LoadIconW(Some(instance), PCWSTR(1 as _)).unwrap_or_default();
        let cursor = LoadCursorW(None, IDC_ARROW)?;
        for (name, procedure, style) in [
            (CLASS, top_proc as unsafe extern "system" fn(_, _, _, _) -> _, CS_HREDRAW),
            (VIDEO_CLASS, video_proc, CS_DBLCLKS),
        ] {
            let class = WNDCLASSW {
                style,
                lpfnWndProc: Some(procedure),
                hInstance: instance,
                hIcon: icon,
                hCursor: cursor,
                hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
                lpszClassName: name,
                ..Default::default()
            };
            RegisterClassW(&class);
        }
        let mut at = POINT::default();
        let _ = GetCursorPos(&mut at);
        let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST), &mut monitor);
        let work = monitor.rcWork;
        let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
        let caption = HSTRING::from(caption);
        // Criada já no monitor certo: o DPI dele define a faixa e as bordas.
        let (x, y) = (work.left, work.top);
        let ex = WINDOW_EX_STYLE::default();
        let top = CreateWindowExW(ex, CLASS, &caption, style, x, y, 640, 480, None, None, Some(instance), None)?;
        let child = |class: PCWSTR, text: PCWSTR, id: usize| {
            let style = WS_CHILD | WS_VISIBLE;
            let menu = Some(HMENU(id as _));
            CreateWindowExW(ex, class, text, style, 0, 0, 1, 1, Some(top), menu, Some(instance), None)
        };
        let label = HSTRING::from(i18n::tr("Devolver", "Give back"));
        let button = child(w!("BUTTON"), PCWSTR(label.as_ptr()), GIVE_BACK_ID)?;
        let video = child(VIDEO_CLASS, PCWSTR::null(), 0)?;
        SendMessageW(button, WM_SETFONT, Some(WPARAM(GetStockObject(DEFAULT_GUI_FONT).0 as usize)), Some(LPARAM(1)));
        shared.top.store(top.0 as isize, Ordering::Relaxed);
        shared.button.store(button.0 as isize, Ordering::Relaxed);
        shared.video.store(video.0 as isize, Ordering::Relaxed);

        // Bordas e título medidos na própria janela, sem supor o tema.
        let (mut outer, inner) = (RECT::default(), client(top));
        let _ = GetWindowRect(top, &mut outer);
        let extra = (outer.right - outer.left - inner.0, outer.bottom - outer.top - inner.1 + strip(top));
        let room = (work.right - work.left - extra.0, work.bottom - work.top - extra.1);
        let size = fit(room, image);
        let (width, height) = (size.width + extra.0, size.height + extra.1);
        let (x, y) = (
            (at.x - width / 2).clamp(work.left, (work.right - width).max(work.left)),
            (at.y - height / 2).clamp(work.top, (work.bottom - height).max(work.top)),
        );
        // Sem tomar o foco: quem está digitando não é interrompido.
        SetWindowPos(top, Some(HWND_TOP), x, y, width, height, SWP_NOACTIVATE | SWP_SHOWWINDOW)?;
        layout(shared, top);
        Ok(top)
    }
}

struct Screen {
    gpu: Gpu,
    swapchain: IDXGISwapChain1,
    size: (u32, u32),
    decoder: Option<Decoder>,
    converter: Option<Converter>,
    last: Option<(Picture, (u32, u32))>,
}

impl Screen {
    fn new(window: HWND) -> windows::core::Result<Self> {
        let gpu = Gpu::new()?;
        let (width, height) = client(window);
        let size = (width.max(1) as u32, height.max(1) as u32);
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: size.0,
            Height: size.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_NONE,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        // SAFETY: janela deste processo, viva até o fim do laço de mensagens.
        let swapchain = unsafe {
            let factory: IDXGIFactory2 = gpu.device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
            let swapchain = factory.CreateSwapChainForHwnd(&gpu.device, window, &desc, None, None)?;
            // Alt+Enter é do aplicativo remoto, não do D3D.
            factory.MakeWindowAssociation(window, DXGI_MWA_NO_ALT_ENTER)?;
            swapchain
        };
        Ok(Self { gpu, swapchain, size, decoder: None, converter: None, last: None })
    }

    fn show(&mut self, video: &Video) -> windows::core::Result<()> {
        let size = (video.width, video.height);
        if self.decoder.as_ref().is_none_or(|d| d.size() != size) {
            // A origem começa cada tamanho novo com um quadro completo.
            (self.last, self.converter) = (None, None);
            self.decoder = Some(Decoder::new(&self.gpu, size)?);
        }
        let Some(decoder) = &self.decoder else { return Ok(()) };
        if let Some(picture) = decoder.decode(&video.data)? {
            self.last = Some((picture, size));
            self.draw()?;
        }
        Ok(())
    }

    /// Ajusta a saída ao tamanho atual do espelho.
    fn fit_window(&mut self, window: HWND) -> windows::core::Result<()> {
        let (width, height) = client(window);
        let size = (width.max(1) as u32, height.max(1) as u32);
        if size != self.size {
            self.converter = None;
            // SAFETY: nenhuma referência aos buffers fica guardada entre desenhos.
            unsafe { self.swapchain.ResizeBuffers(0, size.0, size.1, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))? };
            self.size = size;
        }
        Ok(())
    }

    fn draw(&mut self) -> windows::core::Result<()> {
        let Some((picture, image)) = &self.last else { return Ok(()) };
        if self.converter.is_none() {
            let place: Area = fit((self.size.0 as i32, self.size.1 as i32), (image.0 as i32, image.1 as i32));
            self.converter = Some(Converter::new(&self.gpu, *image, self.size, place, false)?);
        }
        let Some(converter) = &self.converter else { return Ok(()) };
        // SAFETY: buffer de trás da cadeia desta thread, solto antes do próximo desenho.
        unsafe {
            let back: ID3D11Texture2D = self.swapchain.GetBuffer(0)?;
            converter.run(&self.gpu, &picture.texture, picture.slice, &back)?;
            self.swapchain.Present(0, DXGI_PRESENT(0)).ok()
        }
    }
}

fn render(shared: &Shared, frames: Receiver<Render>) -> io::Result<()> {
    media::start().map_err(failed("video support"))?;
    let window = handle(&shared.video);
    let mut screen = Screen::new(window).map_err(failed("graphics card"))?;
    for frame in frames {
        match frame {
            Render::Video(video) => {
                screen.fit_window(window).map_err(failed("video display"))?;
                screen.show(&video).map_err(failed("video decoder"))?;
                shared.set_image(video.width, video.height);
                shared.say(FromMirror::Ack(video.seq));
            }
            Render::Resized => {
                screen.fit_window(window).and_then(|()| screen.draw()).map_err(failed("video display"))?;
            }
        }
    }
    Ok(())
}

/// Escritor único do stdout: a janela nunca espera a rede. Movimentos seguidos viram um só (o mais novo).
fn write(messages: Receiver<FromMirror>) {
    let mut out = BufWriter::new(io::stdout().lock());
    let mut next = messages.recv().ok();
    while let Some(message) = next {
        next = messages.try_recv().ok();
        let stale = matches!((&message, &next), (FromMirror::Pointer { .. }, Some(FromMirror::Pointer { .. })));
        if !stale && write_message(&mut out, &message).is_err() {
            return;
        }
        if next.is_none() {
            next = messages.recv().ok();
        }
    }
}

pub fn run() -> io::Result<()> {
    let mut input = BufReader::new(io::stdin());
    let Frame::Message(FromSource::Open { title, machine, width, height }) = read_frame(&mut input)? else {
        return Err(io::Error::other("the other computer did not describe the window"));
    };
    let caption = move |title: &str| format!("{title} — {machine}");
    let ((out, messages), (render_tx, frames)) = (mpsc::channel(), mpsc::sync_channel(QUEUE));
    let shared = SHARED.get_or_init(|| Shared {
        out,
        render: render_tx,
        active: AtomicBool::new(false),
        in_use: AtomicBool::new(true),
        focused: AtomicBool::new(false),
        top: AtomicIsize::new(0),
        video: AtomicIsize::new(0),
        button: AtomicIsize::new(0),
        image: (AtomicI32::new(width as i32), AtomicI32::new(height as i32)),
    });
    let top = create(&caption(&title), shared.image()).map_err(failed("mirror window"))?;
    thread::spawn(move || write(messages));
    let finish = |shared: &Shared| {
        // SAFETY: mensagem para a janela deste processo; sem ela, não há o que encerrar.
        let _ = unsafe { PostMessageW(Some(handle(&shared.top)), WM_FINISHED, WPARAM(0), LPARAM(0)) };
    };
    thread::spawn(move || {
        if let Err(error) = render(shared, frames) {
            eprintln!("{error}");
            shared.say(FromMirror::Return);
            finish(shared);
        }
    });
    thread::spawn(move || {
        loop {
            match read_frame::<FromSource>(&mut input) {
                Ok(Frame::Video(video)) => drop(shared.render.send(Render::Video(video))),
                Ok(Frame::Message(FromSource::Title(title))) => {
                    let text = HSTRING::from(caption(&title));
                    // SAFETY: janela deste processo; texto vivo durante a chamada.
                    let _ = unsafe { SetWindowTextW(handle(&shared.top), &text) };
                }
                Ok(Frame::Message(FromSource::Open { .. })) => {}
                Ok(Frame::Message(FromSource::Closed | FromSource::Returned)) | Err(_) => break,
            }
        }
        finish(shared);
    });
    let mut message = MSG::default();
    // SAFETY: laço de mensagens da thread que criou a janela.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    let _ = top;
    Ok(())
}
