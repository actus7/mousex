//! Origem: captura a janela (com os menus e diálogos dela), manda o vídeo e aplica a entrada que o espelho devolve.
use crate::{
    geometry::{Area, inside, overlay},
    media::{self, Blender, Capture, Encoder, Gpu, failed, video_size},
};
use mousex_core::{
    keymap,
    window::{Frame, FromMirror, FromSource, Pacer, Video, read_frame, write_message, write_video},
};
use mousex_native::{Button, Event as Input, Injector};
use std::{
    collections::{HashMap, HashSet},
    io::{self, BufReader, BufWriter, Write},
    sync::mpsc::{self, RecvTimeoutError, SyncSender},
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{Direct3D11::ID3D11Texture2D, Dwm::*, Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM, Gdi::*},
        System::Threading::{AttachThreadInput, GetCurrentThreadId},
        UI::{
            Input::KeyboardAndMouse::{INPUT, INPUT_MOUSE, SendInput},
            WindowsAndMessaging::*,
        },
    },
    core::BOOL,
};

/// Ritmo de conferir se a janela ainda existe, mudou de título ou abriu um menu.
const TICK: Duration = Duration::from_millis(40);
/// Avisos e entrada à espera; com a fila cheia a leitura para, e o atraso volta até o espelho.
const QUEUE: usize = 256;
const TITLE_CHARS: usize = 200;
/// Tecla Windows: abriria o menu Iniciar da origem, fora da janela compartilhada.
const WINDOWS_KEYS: [u16; 2] = [0xE3, 0xE7];
/// Classe do espelho (`view.rs`).
const MIRROR: &str = "MouseXMirror";
/// Área de trabalho e barra de tarefas não são janelas de aplicativo.
const SHELL: [&str; 4] = ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd"];

enum Event {
    Image,
    Mirror(FromMirror),
    /// O outro lado sumiu (rede, espelho encerrado).
    End,
}

fn class(window: HWND) -> String {
    let mut name = [0u16; 64];
    // SAFETY: buffer local.
    let length = unsafe { GetClassNameW(window, &mut name) } as usize;
    String::from_utf16_lossy(&name[..length])
}

fn title(window: HWND) -> String {
    let mut text = [0u16; 512];
    // SAFETY: buffer local; janela de outro processo responde pelo cache do sistema, sem esperar por ela.
    let length = unsafe { GetWindowTextW(window, &mut text) } as usize;
    String::from_utf16_lossy(&text[..length]).chars().take(TITLE_CHARS).collect()
}

fn area(rect: RECT) -> Area {
    Area { x: rect.left, y: rect.top, width: rect.right - rect.left, height: rect.bottom - rect.top }
}

/// Retângulo visível, sem a sombra: é o que a captura mostra.
fn bounds(window: HWND) -> Area {
    let mut rect = RECT::default();
    let size = size_of::<RECT>() as u32;
    // SAFETY: ponteiro local com o tamanho certo.
    unsafe {
        if DwmGetWindowAttribute(window, DWMWA_EXTENDED_FRAME_BOUNDS, &mut rect as *mut _ as _, size).is_err() {
            let _ = GetWindowRect(window, &mut rect);
        }
    }
    area(rect)
}

fn work_area(window: HWND) -> Area {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: estrutura local com o tamanho preenchido.
    let _ = unsafe { GetMonitorInfoW(MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST), &mut info) };
    area(info.rcWork)
}

/// Menus, listas e diálogos abertos pela janela: pertencem a ela, ou são menus clássicos da mesma thread.
fn popups(owner: HWND) -> Vec<HWND> {
    struct Search {
        owner: HWND,
        thread: u32,
        found: Vec<HWND>,
    }
    unsafe extern "system" fn each(window: HWND, data: LPARAM) -> BOOL {
        // SAFETY: `data` é a `Search` viva durante o EnumWindows; o resto são consultas sem ponteiros.
        unsafe {
            let search = &mut *(data.0 as *mut Search);
            if window != search.owner && IsWindowVisible(window).as_bool() {
                let menu = GetWindowThreadProcessId(window, None) == search.thread && class(window) == "#32768";
                if menu || GetAncestor(window, GA_ROOTOWNER) == search.owner {
                    search.found.push(window);
                }
            }
        }
        true.into()
    }
    // SAFETY: a callback só usa `search` durante a chamada.
    let mut search = Search { owner, thread: unsafe { GetWindowThreadProcessId(owner, None) }, found: Vec::new() };
    let _ = unsafe { EnumWindows(Some(each), LPARAM(&mut search as *mut Search as isize)) };
    // O Windows lista de cima para baixo; desenhar na ordem inversa deixa o de cima por último.
    search.found.reverse();
    search.found
}

/// Diálogo que abriu fora da janela (o Windows centraliza alguns na tela) vem para dentro: no espelho só aparece
/// o que cai sobre ela. Menus ficam onde estão.
fn bring_inside(popup: HWND, place: Area, base: Area) -> Area {
    // SAFETY: consulta sem ponteiros.
    let style = WINDOW_STYLE(unsafe { GetWindowLongW(popup, GWL_STYLE) } as u32);
    let wanted = Area { width: place.width, height: place.height, ..inside(place, base) };
    if !style.contains(WS_CAPTION) || wanted == place {
        return place;
    }
    let mut outer = RECT::default();
    let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
    // SAFETY: ponteiro local; assíncrono para não esperar um app travado.
    unsafe {
        let _ = GetWindowRect(popup, &mut outer);
        let (x, y) = (wanted.x + outer.left - place.x, wanted.y + outer.top - place.y);
        let _ = SetWindowPos(popup, None, x, y, 0, 0, flags);
    }
    wanted
}

/// Dá o foco do teclado a uma janela. O Windows só atende quem recebeu a última entrada ou divide a fila com a
/// janela ativa: um evento de mouse vazio (não mexe nada) e a junção das filas cobrem os dois casos.
fn activate(window: HWND) {
    let mut nudge = INPUT { r#type: INPUT_MOUSE, ..Default::default() };
    nudge.Anonymous.mi.dwExtraInfo = mousex_native::INPUT_MARKER;
    for _ in 0..3 {
        // SAFETY: estrutura completa; o resto são consultas e mudança de foco sem ponteiros, com as filas separadas
        // logo em seguida.
        unsafe {
            SendInput(&[nudge], size_of::<INPUT>() as i32);
            let (own, front) = (GetCurrentThreadId(), GetWindowThreadProcessId(GetForegroundWindow(), None));
            let attached = front != 0 && front != own && AttachThreadInput(own, front, true).as_bool();
            let _ = SetForegroundWindow(window);
            if attached {
                let _ = AttachThreadInput(own, front, false);
            }
            if GetForegroundWindow() == window {
                return;
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
}

/// Pode receber o teclado aqui: à vista, e não um espelho nem outra janela que também está fora (invisível: ativá-la
/// pareceria que o usuário a escolheu, e ela voltaria sozinha).
fn usable(window: HWND) -> bool {
    // SAFETY: consultas sem ponteiros.
    let shown = unsafe { IsWindowVisible(window).as_bool() && !IsIconic(window).as_bool() };
    shown && class(window) != MIRROR && !mousex_native::is_away(window.0 as isize)
}

/// Próxima janela de aplicativo abaixo de `window`; sem nenhuma, a área de trabalho.
fn next_window(window: HWND) -> HWND {
    let mut next = window;
    // SAFETY: consultas sem ponteiros; a lista acaba em erro.
    unsafe {
        while let Ok(below) = GetWindow(next, GW_HWNDNEXT) {
            next = below;
            let style = WINDOW_EX_STYLE(GetWindowLongW(next, GWL_EXSTYLE) as u32);
            let plain = !style.contains(WS_EX_TOOLWINDOW) && !style.contains(WS_EX_NOACTIVATE);
            if plain && usable(next) && GetAncestor(next, GA_ROOTOWNER) != window && !title(next).is_empty() {
                return next;
            }
        }
        GetShellWindow()
    }
}

struct Popup {
    /// `None`: o sistema não deixou capturar esta (raro); não tenta de novo a cada volta.
    capture: Option<Capture>,
    area: Area,
}

/// A janela de verdade: posição, foco e a entrada aplicada nela.
struct Target {
    window: HWND,
    before: WINDOWPLACEMENT,
    resized: bool,
    /// Dá para deixá-la invisível; senão ela vai para trás das outras.
    hideable: bool,
    /// "Sempre visível" de antes, para voltar igual.
    pinned: bool,
    /// Janela que estava em uso aqui antes de o espelho tomar o foco.
    previous: Option<HWND>,
    /// Outra janela já teve o foco desde que esta saiu da frente: se ele voltar para cá, foi o usuário.
    left: bool,
    injector: Injector,
    focused: bool,
    pressed: HashSet<u8>,
    keys: HashSet<u16>,
}

impl Target {
    fn new(window: HWND) -> Self {
        let mut before = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        // SAFETY: estrutura local com o tamanho preenchido.
        let _ = unsafe { GetWindowPlacement(window, &mut before) };
        Self {
            window,
            before,
            resized: false,
            hideable: true,
            // SAFETY: consulta sem ponteiros.
            pinned: unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST.0 != 0,
            previous: None,
            left: false,
            injector: Injector::default(),
            focused: false,
            pressed: HashSet::new(),
            keys: HashSet::new(),
        }
    }

    fn order(&self, after: HWND) {
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
        // SAFETY: só muda a ordem; assíncrono para não esperar um app travado.
        let _ = unsafe { SetWindowPos(self.window, Some(after), 0, 0, 0, 0, flags) };
    }

    /// Traz para a frente com o foco do teclado. O Windows só deixa quem divide a fila com a janela ativa.
    fn raise(&self) {
        activate(self.window);
        // Mesmo sem o foco, por cima: o clique injetado a ativa. Escondida, ela já está.
        if !self.hideable {
            self.order(HWND_TOPMOST);
            if !self.pinned {
                self.order(HWND_NOTOPMOST);
            }
        }
    }

    /// Fora daqui: invisível, mas desenhando. `clickable` enquanto o espelho está em uso.
    fn put_away(&mut self, clickable: bool) {
        self.hideable = self.hideable && mousex_native::hide_window(self.window.0 as isize, clickable);
        if !self.hideable && !clickable {
            self.order(HWND_BOTTOM);
        }
    }

    /// A janela, ou um menu/diálogo dela.
    fn owns(&self, window: HWND) -> bool {
        // SAFETY: consulta sem ponteiros.
        let root = unsafe { GetAncestor(window, GA_ROOT) };
        root == self.window || popups(self.window).contains(&root)
    }

    fn at(&self, x: i32, y: i32) -> (i32, i32) {
        let base = bounds(self.window);
        (base.x + x, base.y + y)
    }

    /// Só clica no que é da janela: outra por cima receberia um clique que o usuário não vê no espelho.
    fn reachable(&self, (x, y): (i32, i32)) -> bool {
        // SAFETY: consulta sem ponteiros.
        self.owns(unsafe { WindowFromPoint(POINT { x, y }) })
    }

    fn send(&mut self, input: Input) {
        if let Err(error) = self.injector.send(input) {
            eprintln!("input refused by Windows: {error}");
        }
    }

    fn focus(&mut self, focused: bool) {
        self.focused = focused;
        if focused {
            // SAFETY: consulta sem ponteiros.
            let front = unsafe { GetForegroundWindow() };
            if !self.owns(front) {
                self.previous = Some(front);
            }
            self.put_away(true);
            self.raise();
        } else {
            self.release();
            self.put_away(false);
            self.step_aside();
        }
    }

    /// Entrega o teclado a outra janela: invisível, esta engoliria o que se digita aqui.
    fn step_aside(&mut self) {
        // SAFETY: consultas sem ponteiros.
        unsafe {
            if self.owns(GetForegroundWindow()) {
                let to = self.previous.filter(|w| usable(*w)).unwrap_or_else(|| next_window(self.window));
                activate(to);
            }
        }
        self.left = false;
    }

    /// O usuário escolheu a janela neste computador (barra de tarefas, Alt+Tab): quer usá-la aqui.
    fn wanted_here(&mut self) -> bool {
        // SAFETY: consulta sem ponteiros.
        let front = unsafe { GetForegroundWindow() } == self.window;
        self.left |= !front;
        !self.focused && self.left && front
    }

    fn release(&mut self) {
        self.pressed.clear();
        self.keys.clear();
        let _ = self.injector.release_all();
    }

    fn pointer(&mut self, x: i32, y: i32) {
        let (x, y) = self.at(x, y);
        // Arrastando, o ponto pode sair da janela.
        if self.focused && (!self.pressed.is_empty() || self.reachable((x, y))) {
            self.send(Input::Move { x, y });
        }
    }

    fn button(&mut self, code: u8, down: bool, x: i32, y: i32) {
        let Some(button) = [Button::Left, Button::Right, Button::Middle, Button::X1, Button::X2].get(code as usize)
        else {
            return;
        };
        let (x, y) = self.at(x, y);
        if down {
            if !self.reachable((x, y)) {
                self.put_away(true);
                self.raise();
                // A troca de ordem é assíncrona; espera curta em vez de perder o clique.
                let limit = Instant::now() + Duration::from_millis(100);
                while !self.reachable((x, y)) {
                    if Instant::now() > limit {
                        eprintln!("click skipped: another window covers that point");
                        return;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
            self.pressed.insert(code);
        } else if !self.pressed.remove(&code) {
            return;
        }
        self.send(Input::Move { x, y });
        self.send(Input::Button { button: *button, down });
    }

    fn wheel(&mut self, dx: i32, dy: i32) {
        let mut cursor = POINT::default();
        // SAFETY: ponteiro local.
        let _ = unsafe { GetCursorPos(&mut cursor) };
        if !self.focused || !self.reachable((cursor.x, cursor.y)) {
            return;
        }
        for (delta, horizontal) in [(dy, false), (dx, true)] {
            if delta != 0 {
                let delta = delta.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                self.send(Input::Wheel { delta, horizontal });
            }
        }
    }

    fn key(&mut self, hid: u16, down: bool) {
        let Some((scancode, extended)) = keymap::hid_to_win_scancode(hid) else { return };
        // SAFETY: consulta sem ponteiros.
        let allowed = !WINDOWS_KEYS.contains(&hid) && self.focused && self.owns(unsafe { GetForegroundWindow() });
        if down && allowed {
            self.keys.insert(hid);
        } else if down || !self.keys.remove(&hid) {
            return;
        }
        self.send(Input::Key { scancode, extended, down });
    }

    /// Tamanho pedido pelo espelho, na área visível; a janela é mantida inteira dentro da tela.
    fn resize(&mut self, width: u32, height: u32) {
        let (width, height) = (width.min(16_384) as i32, height.min(16_384) as i32);
        // SAFETY: consultas e mudança de tamanho sem ponteiros além do retângulo local.
        unsafe {
            if IsZoomed(self.window).as_bool() {
                let _ = ShowWindowAsync(self.window, SW_SHOWNOACTIVATE);
                thread::sleep(Duration::from_millis(50));
            }
            let (visible, mut outer) = (bounds(self.window), RECT::default());
            if GetWindowRect(self.window, &mut outer).is_err() {
                return;
            }
            let outer = area(outer);
            let place = inside(Area { width, height, ..visible }, work_area(self.window));
            // As bordas invisíveis entram no tamanho que o Windows espera, mas não na imagem.
            let _ = SetWindowPos(
                self.window,
                None,
                place.x + outer.x - visible.x,
                place.y + outer.y - visible.y,
                place.width + outer.width - visible.width,
                place.height + outer.height - visible.height,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
            );
        }
        self.resized = true;
    }

    /// Volta ao lugar e ao tamanho de antes, na frente.
    fn give_back(&mut self) {
        self.release();
        mousex_native::show_window(self.window.0 as isize);
        self.hideable = false;
        if self.resized {
            self.before.flags |= WPF_ASYNCWINDOWPLACEMENT;
            // SAFETY: estrutura preenchida pelo próprio Windows em `new`.
            let _ = unsafe { SetWindowPlacement(self.window, &self.before) };
        }
        self.raise();
    }
}

/// Junta a janela e os popups dela numa imagem só e manda o vídeo no ritmo das confirmações.
struct Stream {
    gpu: Gpu,
    blender: Blender,
    base: Capture,
    popups: HashMap<isize, Popup>,
    /// Popups de baixo para cima.
    order: Vec<isize>,
    canvas: Option<ID3D11Texture2D>,
    encoder: Option<Encoder>,
    software: bool,
    pacer: Pacer,
    tx: SyncSender<Event>,
}

impl Stream {
    fn new(window: HWND, tx: SyncSender<Event>) -> io::Result<Self> {
        let gpu = Gpu::new().map_err(failed("graphics card"))?;
        let blender = Blender::new(&gpu).map_err(failed("graphics card"))?;
        let base = Self::capture(&gpu, window, &tx).map_err(failed("window capture"))?;
        let (popups, order) = (HashMap::new(), Vec::new());
        Ok(Self {
            gpu,
            blender,
            base,
            popups,
            order,
            canvas: None,
            encoder: None,
            software: false,
            pacer: Pacer::default(),
            tx,
        })
    }

    fn capture(gpu: &Gpu, window: HWND, tx: &SyncSender<Event>) -> windows::core::Result<Capture> {
        let tx = tx.clone();
        Capture::new(gpu, window, move || drop(tx.try_send(Event::Image)))
    }

    /// Acompanha menus e diálogos que abriram, fecharam ou se moveram; `true` se a imagem mudou.
    fn track_popups(&mut self, window: HWND) -> bool {
        let now = popups(window);
        let order: Vec<isize> = now.iter().map(|w| w.0 as isize).collect();
        let mut changed = order != self.order;
        self.popups.retain(|id, _| order.contains(id));
        for popup in now {
            let mut place = bounds(popup);
            if !self.popups.contains_key(&(popup.0 as isize)) {
                place = bring_inside(popup, place, bounds(window));
            }
            let known = self
                .popups
                .entry(popup.0 as isize)
                .or_insert_with(|| Popup { capture: Self::capture(&self.gpu, popup, &self.tx).ok(), area: place });
            changed |= known.area != place;
            known.area = place;
        }
        self.order = order;
        changed
    }

    fn update(&mut self) -> windows::core::Result<bool> {
        let mut changed = self.base.update(&self.gpu)?;
        for popup in self.popups.values_mut().filter_map(|p| p.capture.as_mut()) {
            // Um popup que fecha no meio da leitura não derruba o vídeo da janela.
            changed |= popup.update(&self.gpu).unwrap_or(false);
        }
        Ok(changed)
    }

    fn compose(&mut self, window: HWND) -> windows::core::Result<Option<(ID3D11Texture2D, (u32, u32))>> {
        let Some(image) = &self.base.image else { return Ok(None) };
        let (width, height) = self.base.size();
        let size = video_size(width, height);
        if self.encoder.as_ref().is_none_or(|e| e.size() != size) || self.canvas.is_none() {
            self.canvas = Some(self.gpu.texture(size.0, size.1, DXGI_FORMAT_B8G8R8A8_UNORM)?);
            self.encoder = Some(Encoder::new(&self.gpu, size, self.software)?);
        }
        let Some(canvas) = self.canvas.clone() else { return Ok(None) };
        let base = Area { width: width.min(size.0 as i32), height: height.min(size.1 as i32), ..bounds(window) };
        self.gpu.copy(image, Area { x: 0, y: 0, ..base }, &canvas, (0, 0));
        let mut layers = Vec::new();
        for popup in self.order.iter().filter_map(|id| self.popups.get(id)) {
            let Some((capture, image)) = popup.capture.as_ref().and_then(|c| Some((c, c.image.as_ref()?))) else {
                continue;
            };
            let (width, height) = capture.size();
            if let Some((at, crop)) = overlay(Area { width, height, ..popup.area }, base) {
                layers.push((image.clone(), crop, at));
            }
        }
        if !layers.is_empty() {
            self.blender.draw(&canvas, &layers)?;
        }
        Ok(Some((canvas, size)))
    }

    /// Manda a imagem atual, se o destino estiver em dia; senão ela sai na próxima confirmação.
    fn push(&mut self, window: HWND, out: &mut impl Write) -> io::Result<()> {
        if self.base.image.is_none() || !self.pacer.image() {
            return Ok(());
        }
        let Some((canvas, (width, height))) = self.compose(window).map_err(failed("video encoder"))? else {
            return Ok(());
        };
        let Some(encoder) = self.encoder.as_mut() else { return Ok(()) };
        let mut data = encoder.encode(&self.gpu, &canvas).map_err(failed("video encoder"))?;
        if data.is_empty() && !self.software {
            // Codificador de hardware que segura quadros não serve: a última imagem nunca chegaria.
            eprintln!("the hardware encoder holds frames; using the software one");
            self.software = true;
            let mut encoder = Encoder::new(&self.gpu, (width, height), true).map_err(failed("video encoder"))?;
            data = encoder.encode(&self.gpu, &canvas).map_err(failed("video encoder"))?;
            self.encoder = Some(encoder);
        }
        if data.is_empty() {
            return Err(io::Error::other("the video encoder returned no image"));
        }
        write_video(out, &Video { seq: self.pacer.next_seq(), width, height, data })
    }
}

fn check(window: HWND) -> io::Result<()> {
    // SAFETY: consulta sem ponteiros.
    if !unsafe { IsWindow(Some(window)) }.as_bool() {
        return Err(io::Error::other("the window no longer exists"));
    }
    if SHELL.contains(&class(window).as_str()) {
        return Err(io::Error::other("the desktop and the taskbar cannot be moved"));
    }
    Ok(())
}

pub fn run(window: isize, machine: &str) -> io::Result<()> {
    let window = HWND(window as _);
    check(window)?;
    media::start().map_err(failed("video support"))?;
    let (tx, events) = mpsc::sync_channel(QUEUE);
    let mut stream = Stream::new(window, tx.clone())?;
    let mut target = Target::new(window);
    let mut out = BufWriter::new(io::stdout().lock());
    let mut shown = title(window);
    let size = bounds(window);
    let (width, height) = video_size(size.width, size.height);
    write_message(&mut out, &FromSource::Open { title: shown.clone(), machine: machine.into(), width, height })?;
    thread::spawn(move || {
        let mut input = BufReader::new(io::stdin());
        while let Ok(frame) = read_frame::<FromMirror>(&mut input) {
            // O espelho não manda vídeo.
            let Frame::Message(message) = frame else { break };
            if tx.send(Event::Mirror(message)).is_err() {
                return;
            }
        }
        let _ = tx.send(Event::End);
    });
    // Inteira na tela: o clique injetado não alcança a parte que estiver para fora.
    if inside(size, work_area(window)) != size && !unsafe { IsZoomed(window) }.as_bool() {
        target.resize(size.width as u32, size.height as u32);
    }
    target.put_away(false);
    target.step_aside();
    let result = serve(window, &events, &mut stream, &mut target, &mut out, &mut shown);
    // SAFETY: consulta sem ponteiros.
    if unsafe { IsWindow(Some(window)) }.as_bool() {
        target.give_back();
        let _ = write_message(&mut out, &FromSource::Returned);
    } else {
        let _ = write_message(&mut out, &FromSource::Closed);
    }
    result
}

/// Até a janela fechar, o espelho devolvê-la ou a ligação cair.
fn serve(
    window: HWND,
    events: &mpsc::Receiver<Event>,
    stream: &mut Stream,
    target: &mut Target,
    out: &mut impl Write,
    shown: &mut String,
) -> io::Result<()> {
    let mut checked = Instant::now();
    loop {
        let first = match events.recv_timeout(TICK) {
            Ok(event) => Some(event),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        let mut push = false;
        // Tudo que já chegou de uma vez: várias imagens na fila viram um quadro só.
        for event in first.into_iter().chain(std::iter::from_fn(|| events.try_recv().ok())) {
            match event {
                Event::Image => push = true,
                Event::End | Event::Mirror(FromMirror::Return) => return Ok(()),
                Event::Mirror(FromMirror::Ack(seq)) => push |= stream.pacer.ack(seq),
                Event::Mirror(FromMirror::Focus(focused)) => target.focus(focused),
                Event::Mirror(FromMirror::Pointer { x, y }) => target.pointer(x, y),
                Event::Mirror(FromMirror::Button { button, down, x, y }) => target.button(button, down, x, y),
                Event::Mirror(FromMirror::Wheel { dx, dy }) => target.wheel(dx, dy),
                Event::Mirror(FromMirror::Key { hid, down }) => target.key(hid, down),
                Event::Mirror(FromMirror::Resize { width, height }) => target.resize(width, height),
                Event::Mirror(FromMirror::Close) => {
                    // SAFETY: pedido assíncrono, o mesmo do X da janela; ela decide.
                    let _ = unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
                }
            }
        }
        // SAFETY: consultas sem ponteiros.
        if !unsafe { IsWindow(Some(window)) }.as_bool() {
            return Ok(());
        }
        if checked.elapsed() >= TICK {
            checked = Instant::now();
            // SAFETY: minimizada ela para de gerar imagem; volta sem tomar o foco.
            unsafe {
                if IsIconic(window).as_bool() {
                    let _ = ShowWindowAsync(window, SW_SHOWNOACTIVATE);
                }
            }
            if target.wanted_here() {
                return Ok(());
            }
            push |= stream.track_popups(window);
            // Um aviso de imagem perdido com a fila cheia não deixa o espelho para trás.
            push |= stream.update().map_err(failed("window capture"))?;
            let now = title(window);
            if now != *shown {
                write_message(out, &FromSource::Title(now.clone()))?;
                *shown = now;
            }
        }
        if push {
            stream.update().map_err(failed("window capture"))?;
            stream.push(window, out)?;
        }
    }
}
