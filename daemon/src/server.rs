//! Papel servidor: captura a entrada física, roteia pelo cursor virtual e fala com cada cliente.
use crate::clip::Clip;
use crate::platform::{clipboard_read, clipboard_write};
use crate::{
    clip,
    layout::{connected_view, home_arrangement, native_id, rebuild},
    log, os, platform,
    transfer_progress::Progress,
    transfer_ui,
};
use mousex_core::{
    Direction, ScreenLayout,
    identity::DeviceIdentity,
    keymap,
    net::{self, Link},
    pairing::{Allowlist, PeerRecord, pairing_code},
    proto::{Control, MonitorInfo, Motion, read_control, write_control},
    router::{Action, Router, machine_toward, machines_in_order, plausible_delta},
    screen_numbers,
};
use os::{Button, Event, Hotkey, TrayCommand, TrayStatus};
use std::{
    collections::{BTreeSet, HashMap},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// A cada intervalo, se houve entrada física há pouco, as outras máquinas são mantidas acordadas.
const ACTIVITY_INTERVAL: Duration = Duration::from_secs(30);
const ACTIVE_WINDOW: Duration = Duration::from_secs(60);
/// Mesmo ritmo dos clientes para notar resolução nova nas telas deste computador.
const HOME_MONITOR_POLL: Duration = Duration::from_secs(2);
/// Vigia dos clientes: um ping a cada `PING_INTERVAL`. A conexão QUIC pode seguir viva (o keepalive responde)
/// com o cliente sem aplicar nada; quem já respondeu e fica `SILENCE` calado é reconectado e volta em ~1 s.
const PING_INTERVAL: Duration = Duration::from_secs(2);
const SILENCE: Duration = Duration::from_secs(8);
/// Movimentos atrás do enviado numa resposta, ou não enviados num intervalo do vigia: movimento parado.
const MOTION_LAG: u32 = 100;
/// Bloqueio com entrada física recente foi pedido pelo usuário (Win+L); mais antigo é inatividade, e aí o
/// usuário pode estar usando o teclado de outra máquina: ela não é bloqueada.
const LOCK_INTENT_WINDOW: Duration = Duration::from_secs(10);

fn user_locked(since_input: Duration) -> bool {
    since_input <= LOCK_INTENT_WINDOW
}
/// Recusa lembrada: o mesmo par não reabre o diálogo durante esse tempo.
const REJECTION_MEMORY: Duration = Duration::from_secs(10 * 60);

#[derive(Default)]
struct Rejections(HashMap<String, Instant>);

impl Rejections {
    fn recent(&self, fingerprint: &str, now: Instant) -> bool {
        self.0.get(fingerprint).is_some_and(|&at| now.saturating_duration_since(at) < REJECTION_MEMORY)
    }
    fn reject(&mut self, fingerprint: &str, now: Instant) {
        self.0.retain(|_, &mut at| now.saturating_duration_since(at) < REJECTION_MEMORY);
        self.0.insert(fingerprint.into(), now);
    }
}

static REJECTIONS: LazyLock<Mutex<Rejections>> = LazyLock::new(Mutex::default);
/// Um diálogo de pareamento por vez; os demais pedidos são recusados sem abrir janela.
static PAIRING_OPEN: AtomicBool = AtomicBool::new(false);
/// Scancodes (set 1) usados pela hotkey de emergência Ctrl+Alt+Shift+Home.
const CTRL: u16 = 0x1D;
const ALT: u16 = 0x38;
const LSHIFT: u16 = 0x2A;
const RSHIFT: u16 = 0x36;
const HOME: (u16, bool) = (0x47, true);

enum Msg {
    Input(Event),
    Connected {
        machine: String,
        client: Client,
    },
    Monitors {
        machine: String,
        id: usize,
        monitors: Vec<MonitorInfo>,
    },
    Disconnected {
        machine: String,
        id: usize,
    },
    Clipboard {
        from: String,
        clip: Clip,
    },
    /// Cópia feita aqui, lida e enviada a `to` ao entrar nele.
    HomeCopied {
        to: String,
        clip: Clip,
        /// Sequência do clipboard lida; outra cópia feita aqui depois torna esta velha.
        seq: u32,
    },
    /// Editor fechado: o layout salvo pode ter mudado.
    LayoutEdited,
    /// `mousex side` ou a janela de status trocaram o lado do outro computador no layout salvo.
    #[cfg(target_os = "linux")]
    LayoutChanged,
    /// Botão "Identificar telas" do editor.
    Identify,
    /// Relógio da atividade (manter as outras máquinas acordadas).
    Tick,
    /// Resposta de um cliente ao ping do vigia.
    Pong {
        machine: String,
        id: usize,
        n: u32,
        motion: u32,
    },
    /// Relógio do vigia dos clientes.
    Watch,
    /// Telas deste computador mudaram (resolução, monitor ligado ou desligado).
    HomeMonitorsChanged,
}

/// Canal do loop para a janela de status, que roda no mesmo processo, pedir a releitura do layout. Reiniciar
/// o agente não serve: no GNOME isso pede de novo a permissão de capturar teclado e mouse.
#[cfg(target_os = "linux")]
static RELOAD: std::sync::OnceLock<mpsc::UnboundedSender<Msg>> = std::sync::OnceLock::new();

/// Relê o layout salvo no agente deste processo; `false` se o agente não roda aqui.
#[cfg(target_os = "linux")]
pub fn reload_layout() -> bool {
    RELOAD.get().is_some_and(|tx| tx.send(Msg::LayoutChanged).is_ok())
}

/// Editor de telas instalado ao lado do agente.
const EDITOR: &str = os::EDITOR;

struct Client {
    conn: quinn::Connection,
    control: mpsc::UnboundedSender<Control>,
    /// Ids nativos na ordem do Hello: o índice vai no datagrama de movimento.
    ids: Vec<String>,
    /// Monitores do último Hello: reconstruir o layout nunca perde um cliente conectado.
    monitors: Vec<MonitorInfo>,
    seq: u32,
    /// Versão do MouseX que o cliente informou no Hello (`None` em versões antigas).
    version: Option<String>,
    /// Aceita e manda janelas (`window.rs`).
    windows: bool,
    watch: Watch,
}

impl Client {
    fn send(&self, message: Control) {
        let _ = self.control.send(message);
    }
}

/// No máximo uma linha de log por `EVERY`; conta o que foi omitido para a próxima linha dizer quanto foi.
#[derive(Default)]
struct LogThrottle {
    last: Option<Instant>,
    omitted: u32,
}

impl LogThrottle {
    const EVERY: Duration = Duration::from_secs(1);

    /// `Some(n)`: pode logar agora, e `n` linhas foram omitidas desde a última; `None`: omite esta.
    fn take(&mut self, now: Instant) -> Option<u32> {
        if self.last.is_some_and(|last| now.saturating_duration_since(last) < Self::EVERY) {
            self.omitted = self.omitted.saturating_add(1);
            return None;
        }
        self.last = Some(now);
        Some(std::mem::take(&mut self.omitted))
    }
}

/// Vigia de um cliente: só a resposta do loop dele mostra que teclas e movimento estão sendo aplicados.
#[derive(Default)]
struct Watch {
    /// Último ping: número e sequência do último movimento enviado até ele.
    ping: (u32, u32),
    /// Última resposta. `None` em quem nunca respondeu (versão antiga): esse só conta o movimento não enviado.
    answered: Option<Instant>,
    /// Respostas seguidas com o movimento parado atrás do enviado.
    lagging: u8,
    /// Movimento enviado até o ping anterior e movimento aplicado na resposta anterior: só há travamento se houve
    /// movimento novo no intervalo e o cliente não andou. Sem isso, uma rajada de datagramas perdidos seguida do
    /// usuário parar (ou voltar ao servidor) deixaria a diferença congelada e derrubaria um cliente saudável.
    prev_sent: u32,
    last_applied: Option<u32>,
    /// Movimentos para este cliente que não saíram desde o último ping (tela fora da lista dele, envio recusado).
    unsent: u32,
}

impl Watch {
    /// Próximo ping, com a sequência do último movimento enviado; zera a conta do não enviado.
    fn ping(&mut self, sent: u32) -> u32 {
        self.prev_sent = self.ping.1;
        self.ping = (self.ping.0.wrapping_add(1), sent);
        self.unsent = 0;
        self.ping.0
    }

    fn pong(&mut self, now: Instant, n: u32, applied: u32) {
        self.answered = Some(now);
        if n == self.ping.0 {
            // Com sinal: o cliente pode já ter aplicado movimento enviado depois do ping.
            let behind = self.ping.1.wrapping_sub(applied) as i32 > MOTION_LAG as i32;
            let sent_moved = self.ping.1 != self.prev_sent;
            let stuck = self.last_applied.is_none_or(|last| last == applied);
            self.lagging = if behind && sent_moved && stuck { self.lagging.saturating_add(1) } else { 0 };
            self.last_applied = Some(applied);
        }
    }

    /// O próprio servidor ficou parado: as respostas na fila ainda não foram contadas, então recomeça a espera.
    fn rearm(&mut self, now: Instant) {
        self.answered = self.answered.map(|_| now);
        self.lagging = 0;
    }

    /// Por que reconectar o cliente, se ele parou de receber ou de aplicar a entrada.
    fn stalled(&self, now: Instant) -> Option<String> {
        if self.unsent > MOTION_LAG {
            return Some(format!("is not getting the mouse motion ({} moves not sent)", self.unsent));
        }
        let answered = self.answered?;
        if now.saturating_duration_since(answered) >= SILENCE {
            Some(format!("stopped answering for {} s", SILENCE.as_secs()))
        } else if self.lagging >= 2 {
            Some("stopped applying the mouse motion".into())
        } else {
            None
        }
    }
}

/// O agente anterior (atualização, reinstalação) pode levar alguns segundos para soltar as portas;
/// no Windows a tarefa não religa um agente que saiu com erro, então esperar aqui evita ficar parado.
const PORT_WAIT: Duration = Duration::from_secs(15);

async fn bind_with_retry<T>(mut open: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let deadline = Instant::now() + PORT_WAIT;
    loop {
        match open() {
            Err(error) if error.kind() == io::ErrorKind::AddrInUse && Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            result => return result,
        }
    }
}

pub async fn run(machine: String, identity: DeviceIdentity, dir: PathBuf) -> io::Result<()> {
    let endpoint = bind_with_retry(|| net::server_endpoint(&identity, net::PORT)).await?;
    let _advertiser =
        bind_with_retry(|| mousex_core::discovery::Advertiser::start(&identity.fingerprint, &machine, net::PORT))
            .await?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    #[cfg(target_os = "linux")]
    let _ = RELOAD.set(tx.clone());
    tokio::spawn(accept_loop(endpoint, tx.clone(), dir.clone(), machine.clone()));
    log(&format!("server {machine} listening on port {}", net::PORT));
    crate::activity::set("listening", "");
    // Capture may wait on the portal dialog. The port is already open.
    let (_input, events) = os::start_input()?;
    let hook_tx = tx.clone();
    // Ponte da thread dos hooks (canal std) para o loop tokio; o hook em si nunca espera.
    std::thread::Builder::new().name("mousex-ponte".into()).spawn(move || {
        while let Ok(event) = events.recv() {
            if hook_tx.send(Msg::Input(event)).is_err() {
                break;
            }
        }
    })?;
    let tick_tx = tx.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(ACTIVITY_INTERVAL);
        loop {
            ticker.tick().await;
            if tick_tx.send(Msg::Tick).is_err() {
                break;
            }
        }
    });
    let watch_tx = tx.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(PING_INTERVAL);
        // Sem isto, depois de uma parada longa os ticks perdidos saem em rajada.
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if watch_tx.send(Msg::Watch).is_err() {
                break;
            }
        }
    });
    // Resolução ou tela trocada neste computador: o layout passa a usar o tamanho novo, como nos clientes.
    let monitor_tx = tx.clone();
    tokio::spawn(async move {
        let mut last = os::home_monitors();
        let mut poll = tokio::time::interval(HOME_MONITOR_POLL);
        loop {
            poll.tick().await;
            let now = os::home_monitors();
            if now != last {
                last = now;
                if monitor_tx.send(Msg::HomeMonitorsChanged).is_err() {
                    break;
                }
            }
        }
    });
    let mut state = State::new(machine, dir.join("layout.json"), tx);
    state.update_tray();
    while let Some(message) = rx.recv().await {
        state.handle(message);
    }
    Ok(())
}

async fn accept_loop(endpoint: quinn::Endpoint, tx: mpsc::UnboundedSender<Msg>, dir: PathBuf, home: String) {
    loop {
        match net::accept(&endpoint).await {
            Ok(link) => {
                tokio::spawn(serve_client(link, tx.clone(), dir.clone(), home.clone()));
            }
            Err(net::NetError::Closed) => break,
            Err(error) => log(&format!("connection refused: {error}")),
        }
    }
}

fn close_reason(conn: &quinn::Connection) -> String {
    match conn.close_reason() {
        Some(error) => error.to_string(),
        None => "control stream ended".into(),
    }
}

/// Autoriza (allowlist ou pareamento com diálogo) e cuida das tasks de I/O de um cliente.
async fn serve_client(link: Link, tx: mpsc::UnboundedSender<Msg>, dir: PathBuf, home: String) {
    let Link { conn, peer_fingerprint, mut control_tx, mut control_rx } = link;
    let Ok(Ok(Control::Hello { machine: claimed, monitors, version, windows })) =
        tokio::time::timeout(HELLO_TIMEOUT, read_control(&mut control_rx)).await
    else {
        conn.close(1u32.into(), b"hello ausente");
        return;
    };
    // Identidade vinculada ao certificado: o nome do Hello só vale no primeiro pareamento.
    let Some(machine) = authorize(&dir, &conn, &peer_fingerprint, &claimed, &home).await else {
        log(&format!("pairing refused: {claimed}"));
        conn.close(crate::client::REJECTED.into(), b"recusado");
        return;
    };
    // Nome deste servidor para o ícone do cliente (Mac e Linux); se a escrita falhar, a conexão já caiu.
    if write_control(&mut control_tx, &Control::Server { machine: home.clone(), windows: crate::window::enabled() })
        .await
        .is_err()
    {
        conn.close(1u32.into(), b"escrita");
        return;
    }
    log(&format!("client connected: {machine}"));
    let (control, mut outgoing) = mpsc::unbounded_channel::<Control>();
    // Escritor único do stream de controle: o loop de roteamento nunca espera a rede.
    tokio::spawn(async move {
        while let Some(message) = outgoing.recv().await {
            if write_control(&mut control_tx, &message).await.is_err() {
                break;
            }
        }
    });
    let id = conn.stable_id();
    let ids = monitors.iter().map(|m| m.id.clone()).collect();
    let _ = tx.send(Msg::Connected {
        machine: machine.clone(),
        client: Client {
            conn: conn.clone(),
            control,
            ids,
            monitors,
            seq: 0,
            version,
            windows: windows && crate::window::enabled(),
            watch: Watch::default(),
        },
    });
    let clip_conn = conn.clone();
    let clip_tx = tx.clone();
    let clip_machine = machine.clone();
    let clip_task = tokio::spawn(async move {
        while let Ok(stream) = clip_conn.accept_uni().await {
            let (tx, from) = (clip_tx.clone(), clip_machine.clone());
            tokio::spawn(async move {
                let progress = std::sync::Arc::new(Progress::default());
                transfer_ui::watch(progress.clone());
                let clip = clip::receive(stream, &clip::inbox(), &progress).await;
                progress.finish();
                if let Some(clip) = clip {
                    let _ = tx.send(Msg::Clipboard { from, clip });
                }
            });
        }
    });
    let window_task = tokio::spawn(crate::window::receive(conn.clone()));
    while let Ok(message) = mousex_core::proto::read_known(&mut control_rx).await {
        match message {
            Control::Hello { monitors, .. } => {
                let _ = tx.send(Msg::Monitors { machine: machine.clone(), id, monitors });
            }
            Control::Pong { n, motion } => {
                let _ = tx.send(Msg::Pong { machine: machine.clone(), id, n, motion });
            }
            _ => {}
        }
    }
    clip_task.abort();
    window_task.abort();
    log(&format!("client disconnected: {machine} ({})", close_reason(&conn)));
    let _ = tx.send(Msg::Disconnected { machine, id });
}

/// Nome vinculado ao fingerprint no pareamento; `None` se o par não está autorizado.
fn bound_name(peers: &[PeerRecord], fingerprint: &str, _claimed: &str) -> Option<String> {
    peers.iter().find(|p| p.fingerprint == fingerprint).map(|p| p.name.clone())
}

/// Nome livre para um par novo: duas máquinas nunca dividem a mesma identidade.
fn unique_name(peers: &[PeerRecord], claimed: &str, home: &str) -> String {
    // O nome da casa é reservado: um cliente com ele seria tratado como monitor da casa.
    let taken = |name: &str| name == home || peers.iter().any(|p| p.name == name);
    if !taken(claimed) {
        return claimed.into();
    }
    (2..).map(|n| format!("{claimed}-{n}")).find(|name| !taken(name)).expect("sequência infinita")
}

/// Par conhecido → nome do pareamento. Par novo → diálogo com código; aceito, grava com nome único.
async fn authorize(
    dir: &Path,
    conn: &quinn::Connection,
    fingerprint: &str,
    claimed: &str,
    home: &str,
) -> Option<String> {
    let mut allowlist = Allowlist::load(dir).ok()?;
    if let Some(name) = bound_name(allowlist.list(), fingerprint, claimed) {
        return Some(name);
    }
    if REJECTIONS.lock().is_ok_and(|r| r.recent(fingerprint, Instant::now())) {
        return None;
    }
    if PAIRING_OPEN.swap(true, Ordering::AcqRel) {
        return None;
    }
    let name = unique_name(allowlist.list(), claimed, home);
    let code = pairing_code(&net::pairing_secret(conn), fingerprint);
    let text = mousex_core::i18n::lang().pick(
        format!("Permitir que \"{name}\" seja controlado pelo teclado e pelo mouse deste computador?\n\nCódigo: {code:06}\n\nConfirme somente se o mesmo código aparece no outro computador."),
        format!("Allow \"{name}\" to be controlled by this computer's keyboard and mouse?\n\nCode: {code:06}\n\nConfirm only if the same code is shown on the other computer."),
    );
    let title = mousex_core::i18n::tr("MouseX — pareamento", "MouseX — pairing");
    let accepted = tokio::task::spawn_blocking(move || platform::ask_yes_no(title, &text)).await.unwrap_or(false);
    PAIRING_OPEN.store(false, Ordering::Release);
    if !accepted {
        if let Ok(mut rejections) = REJECTIONS.lock() {
            rejections.reject(fingerprint, Instant::now());
        }
        return None;
    }
    allowlist.confirm(PeerRecord { fingerprint: fingerprint.into(), name: name.clone() }, true).is_ok().then_some(name)
}

struct State {
    home: String,
    layout_path: PathBuf,
    layout: ScreenLayout,
    router: Router,
    clients: HashMap<String, Client>,
    remote: Option<String>,
    /// Monitor (id global) e posição local atuais do cursor remoto, para cliques.
    cursor: (String, i32, i32),
    held: BTreeSet<(u16, bool)>,
    held_buttons: BTreeSet<Button>,
    /// Compartilhado com as tasks bloqueantes de clipboard (leitura e escrita fora do loop).
    home_clip_seq: Arc<AtomicU32>,
    /// Clipboard da casa quando o cursor voltou: resposta tardia do remoto não sobrescreve cópia mais nova.
    pull_seq: u32,
    /// Última cópia, para chegar também às máquinas a mais de um salto da origem.
    relay: clip::Relay,
    tx: mpsc::UnboundedSender<Msg>,
    editor_open: Arc<AtomicBool>,
    /// Compartilhamento pausado pelo menu: o cursor não sai de casa.
    paused: bool,
    /// Última entrada física (teclado ou mouse), para manter as outras máquinas acordadas.
    last_input: Instant,
    /// Sessão bloqueada: ninguém é mantido acordado até a próxima entrada física (após o desbloqueio).
    session_locked: bool,
    /// Movimentos e teclas repassados ao remoto desde o último relógio (rastro no log).
    remote_moves: u32,
    remote_keys: u32,
    /// Último relógio do vigia: um intervalo muito maior que o ping é o servidor que parou, não o cliente.
    last_watch: Instant,
    /// Limita a linha "barrier at …": uma por movimento do mouse enchia o log e apagava o histórico em ~1 h.
    barrier_log: LogThrottle,
}

impl State {
    fn new(home: String, layout_path: PathBuf, tx: mpsc::UnboundedSender<Msg>) -> Self {
        let layout = rebuild(&read_saved(&layout_path), &home, &os::home_monitors(), &[]);
        let router = Router::new(connected_view(&layout, &home, &[]), &home);
        Self {
            home,
            layout_path,
            layout,
            router,
            clients: HashMap::new(),
            remote: None,
            cursor: (String::new(), 0, 0),
            held: BTreeSet::new(),
            held_buttons: BTreeSet::new(),
            home_clip_seq: Arc::new(AtomicU32::new(platform::clipboard_seq())),
            pull_seq: platform::clipboard_seq(),
            relay: clip::Relay::default(),
            tx,
            editor_open: Arc::new(AtomicBool::new(false)),
            paused: false,
            last_input: Instant::now(),
            session_locked: false,
            remote_moves: 0,
            remote_keys: 0,
            last_watch: Instant::now(),
            barrier_log: LogThrottle::default(),
        }
    }

    fn handle(&mut self, message: Msg) {
        match message {
            Msg::Input(event) => self.input(event),
            Msg::Connected { machine, client } => {
                if let Some(previous) = self.clients.insert(machine, client) {
                    previous.conn.close(0u32.into(), b"new connection for this device");
                }
                self.rebuild_layout();
            }
            Msg::Monitors { machine, id, monitors } => {
                if let Some(client) = self.clients.get_mut(&machine).filter(|c| c.conn.stable_id() == id) {
                    let ids: Vec<String> = monitors.iter().map(|m| m.id.clone()).collect();
                    if ids != client.ids {
                        log(&format!("{machine}: screens now {}", ids.join(", ")));
                    }
                    client.ids = ids;
                    client.monitors = monitors;
                }
                self.rebuild_layout();
            }
            Msg::Pong { machine, id, n, motion } => {
                if let Some(client) = self.clients.get_mut(&machine).filter(|c| c.conn.stable_id() == id) {
                    client.watch.pong(Instant::now(), n, motion);
                }
            }
            Msg::Watch => self.watch_clients(),
            Msg::Disconnected { machine, id } => {
                if self.clients.get(&machine).is_some_and(|c| c.conn.stable_id() == id) {
                    self.clients.remove(&machine);
                    let action = self.router.on_disconnect(&machine);
                    self.apply(action);
                    self.refresh_router();
                }
            }
            Msg::Tick => self.keep_others_awake(),
            Msg::HomeMonitorsChanged => {
                log("this computer's screens changed; layout updated");
                self.rebuild_layout();
            }
            Msg::LayoutEdited => {
                self.apply_home_arrangement();
                self.rebuild_layout();
                log("layout reloaded from the editor");
            }
            #[cfg(target_os = "linux")]
            Msg::LayoutChanged => {
                self.rebuild_layout();
                log("layout reloaded: the other computer changed sides");
            }
            Msg::Identify => self.identify_screens(),
            Msg::Clipboard { from, clip } => match self.remote.clone() {
                // Gravação do próprio servidor (cópia repassada) não conta como cópia mais nova daqui.
                None if ![self.pull_seq, self.home_clip_seq.load(Ordering::Relaxed)]
                    .contains(&platform::clipboard_seq()) =>
                {
                    log("remote clipboard dropped: a newer copy was made on this computer");
                }
                None => {
                    self.relay.copied(clip.clone(), &from, Some(&self.home));
                    self.write_home(clip);
                }
                Some(target) if target != from => {
                    self.relay.copied(clip.clone(), &from, Some(&target));
                    self.send_clip(&target, clip);
                }
                Some(_) => self.relay.copied(clip, &from, None),
            },
            // Leitura lenta: o cursor pode já estar em outro remoto, e uma cópia mais nova (remota ou daqui) vence.
            Msg::HomeCopied { to, clip, seq } if self.relay.is_empty() && seq == platform::clipboard_seq() => {
                let home = self.home.clone();
                self.relay.copied(clip, &home, Some(&to));
                if let Some(remote) = self.remote.clone() {
                    self.deliver_relay(&remote);
                }
            }
            Msg::HomeCopied { .. } => {}
        }
    }

    fn input(&mut self, event: Event) {
        if matches!(
            event,
            Event::Key { .. } | Event::Move { .. } | Event::Delta { .. } | Event::Button { .. } | Event::Wheel { .. }
        ) {
            self.last_input = Instant::now();
            self.session_locked = false;
        }
        match event {
            Event::Key { scancode, extended, down } => {
                if down {
                    self.held.insert((scancode, extended));
                } else {
                    self.held.remove(&(scancode, extended));
                }
                if down && (scancode, extended) == HOME && self.hotkey_modifiers() {
                    log("emergency hotkey");
                    let action = self.router.force_home();
                    self.apply(action);
                    return;
                }
                if down && self.remote.is_some() {
                    self.remote_keys = self.remote_keys.saturating_add(1);
                }
                if let Some(client) = self.focused() {
                    match keymap::win_scancode_to_hid(scancode, extended) {
                        Some(hid) => client.send(Control::Key { hid, down }),
                        // Tecla fora da tabela não chega ao remoto: deixa rastro para corrigir o mapa.
                        None if down => log(&format!("unmapped key: scancode {scancode:#04x} extended={extended}")),
                        None => {}
                    }
                }
            }
            // Move só conta em casa; Delta só com foco remoto. Eventos atrasados do outro modo são descartados.
            Event::Move { x, y } => {
                if self.remote.is_none() {
                    let action = self.router.on_home_cursor(x, y);
                    if matches!(action, Action::None)
                        && let Some(omitted) = self.barrier_log.take(Instant::now())
                    {
                        let more = if omitted > 0 { format!(" (+{omitted} more)") } else { String::new() };
                        log(&format!("barrier at {x},{y} stayed on this computer{more}"));
                    }
                    self.apply(action);
                    if self.remote.is_none() {
                        os::release_if_pending();
                    }
                }
            }
            Event::Delta { dx, dy } => {
                if self.remote.is_some() && (dx, dy) != (0, 0) && plausible_delta(dx, dy) {
                    self.remote_moves = self.remote_moves.saturating_add(1);
                    let action = self.router.on_delta(dx, dy);
                    self.apply(action);
                }
            }
            Event::Tray(TrayCommand::Arrange) => self.open_editor(),
            Event::Hotkey(Hotkey::Jump(n)) | Event::Tray(TrayCommand::Jump(n)) => self.jump(n),
            Event::Hotkey(Hotkey::Window(direction)) => self.move_window(direction),
            Event::Hotkey(Hotkey::ToggleLock) | Event::Tray(TrayCommand::LockCursor) => {
                let locked = !self.router.locked();
                self.router.set_locked(locked);
                log(if locked { "cursor locked to the current computer" } else { "cursor unlocked" });
                self.update_tray();
            }
            Event::Tray(TrayCommand::Pause) => {
                self.paused = !self.paused;
                crate::window::set_paused(self.paused);
                self.update_window_arrows();
                if self.paused {
                    let action = self.router.force_home();
                    self.apply(action);
                }
                log(if self.paused { "sharing paused" } else { "sharing resumed" });
                self.update_tray();
            }
            Event::Tray(TrayCommand::Reconnect) => {
                // As máquinas reconectam sozinhas em instantes (backoff curto do cliente).
                log("reconnecting computers");
                for client in self.clients.values() {
                    client.conn.close(0u32.into(), b"reconectar");
                }
            }
            Event::SessionLocked => {
                self.session_locked = true;
                if user_locked(self.last_input.elapsed()) {
                    log("session locked by the user: locking the other computers");
                    for client in self.clients.values() {
                        client.send(Control::Lock);
                    }
                } else {
                    log("session locked after inactivity: other computers keep their own timeout");
                }
            }
            Event::Tray(TrayCommand::ShowLog) => os::open_log(),
            Event::DisplayChange => {
                // Monitores da casa mudaram: bordas recalculadas com as coordenadas novas.
                self.rebuild_layout();
                log("this computer's monitors changed; layout reloaded");
            }
            Event::HooksRestored(true) => log("Windows had removed the input hooks; reinstalled"),
            Event::HooksRestored(false) => {
                // Sem hooks o agente fica surdo: sair deixa o supervisor subir um processo novo.
                log("Windows removed the input hooks and reinstalling failed; restarting the agent");
                std::process::exit(1);
            }
            Event::DesktopSwitch => {
                // Bloqueio, Ctrl+Alt+Del ou UAC: os key-ups não virão; esquece o estado e volta para casa.
                log("desktop switch: key state cleared");
                self.held.clear();
                self.held_buttons.clear();
                self.router.set_held(false);
                let action = self.router.force_home();
                self.apply(action);
            }
            Event::Button { button, down } => {
                if down {
                    self.held_buttons.insert(button);
                } else {
                    self.held_buttons.remove(&button);
                }
                // Arrastando, o cursor fica no computador onde o botão desceu até ele subir.
                self.router.set_held(!self.held_buttons.is_empty());
                let (monitor_id, x, y) = self.cursor.clone();
                if let Some(client) = self.focused() {
                    client.send(Control::Button {
                        button: button_to_u8(button),
                        down,
                        monitor_id: native_id(&monitor_id).into(),
                        x,
                        y,
                    });
                }
            }
            Event::Wheel { delta, horizontal } => {
                let (dx, dy) = if horizontal { (delta as i32, 0) } else { (0, delta as i32) };
                if let Some(client) = self.focused() {
                    client.send(Control::Wheel { dx, dy });
                }
            }
        }
    }

    fn hotkey_modifiers(&self) -> bool {
        let held = |code: u16| self.held.contains(&(code, false)) || self.held.contains(&(code, true));
        held(CTRL) && held(ALT) && (held(LSHIFT) || held(RSHIFT))
    }

    fn focused(&self) -> Option<&Client> {
        self.remote.as_ref().and_then(|machine| self.clients.get(machine))
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::None => {}
            Action::Enter { machine, monitor_id, local_x, local_y } => {
                // Botão pressionado (arrastando) não atravessa: o button-up seria suprimido e o botão ficaria preso aqui.
                if !self.clients.contains_key(&machine) || !self.held_buttons.is_empty() || self.paused {
                    self.router.force_home();
                    return;
                }
                // Teclas seguradas em casa seriam soltas só no remoto: libera aqui antes de suprimir.
                for &(scancode, extended) in &self.held {
                    os::release_key(scancode, extended);
                }
                // Supressão antes de estacionar: daqui em diante o cursor real só se move por SetCursorPos.
                if !os::set_suppress(true) {
                    log("pointer is not captured; cross a screen edge to control the other computer");
                    let back = self.router.force_home();
                    self.apply(back);
                    return;
                }
                let park = os::park_cursor();
                log(&format!("entered {machine} ({monitor_id} {local_x},{local_y}); cursor parked at {park:?}"));
                self.enter(&machine, &monitor_id, local_x, local_y);
                let seq = platform::clipboard_seq();
                if seq == self.home_clip_seq.load(Ordering::Relaxed) {
                    self.deliver_relay(&machine);
                } else if let Some(client) = self.clients.get(&machine) {
                    // A cópia daqui é a mais nova: a anterior não pode chegar ao destino depois dela.
                    self.relay.clear();
                    // Leitura (DIB→PNG, renderização atrasada do Office) nunca no loop com a supressão ligada.
                    // A sequência só é marcada como enviada depois de uma leitura bem-sucedida.
                    let (conn, sent, tx) = (client.conn.clone(), self.home_clip_seq.clone(), self.tx.clone());
                    tokio::spawn(async move {
                        if let Ok(Some(clip)) = tokio::task::spawn_blocking(clipboard_read).await {
                            sent.store(seq, Ordering::Relaxed);
                            clip::send(&conn, &clip).await;
                            let _ = tx.send(Msg::HomeCopied { to: machine, clip, seq });
                        }
                    });
                }
            }
            Action::Move { machine, monitor_id, local_x, local_y } => {
                self.cursor = (monitor_id.clone(), local_x, local_y);
                if let Some(client) = self.clients.get_mut(&machine) {
                    match client.ids.iter().position(|id| id == native_id(&monitor_id)) {
                        Some(index) => {
                            client.seq = client.seq.wrapping_add(1);
                            let motion = Motion { seq: client.seq, monitor: index as u16, x: local_x, y: local_y };
                            if client.conn.send_datagram(motion.encode().to_vec().into()).is_err() {
                                client.watch.unsent += 1;
                            }
                        }
                        // Tela que o cliente não informou: o movimento não tem onde cair, e o vigia conta.
                        None => client.watch.unsent += 1,
                    }
                }
            }
            Action::Switch { from, to, monitor_id, local_x, local_y } => {
                self.leave(&from);
                self.enter(&to, &monitor_id, local_x, local_y);
                self.deliver_relay(&to);
            }
            Action::ReturnHome { global_x, global_y } => {
                // Volta forçada (atalho, queda do cliente): no Linux e no Mac o button-up depois de soltar a captura
                // não chega aqui, e um botão lembrado como pressionado barraria toda entrada seguinte.
                self.held_buttons.clear();
                self.router.set_held(false);
                if let Some(previous) = self.remote.take() {
                    self.pull_seq = platform::clipboard_seq();
                    self.leave(&previous);
                    log(&format!("returned from {previous} to ({global_x},{global_y})"));
                    let home = self.home.clone();
                    self.deliver_relay(&home);
                }
                os::set_suppress(false);
                os::set_cursor(global_x, global_y);
                crate::window::cursor_here(true);
                self.update_window_arrows();
            }
        }
    }

    fn enter(&mut self, machine: &str, monitor_id: &str, x: i32, y: i32) {
        crate::window::cursor_here(false);
        self.remote = Some(machine.into());
        self.update_window_arrows();
        self.cursor = (monitor_id.into(), x, y);
        if let Some(client) = self.clients.get(machine) {
            client.send(Control::Enter { monitor_id: native_id(monitor_id).into(), x, y });
        }
    }

    /// Gravação bloqueante fora do loop de roteamento.
    fn write_home(&self, clip: Clip) {
        let seq = self.home_clip_seq.clone();
        let files = match &clip {
            Clip::Files(paths) => Some(paths.len()),
            _ => None,
        };
        tokio::task::spawn_blocking(move || {
            clipboard_write(&clip);
            seq.store(platform::clipboard_seq(), Ordering::Relaxed);
            if let Some(count) = files {
                transfer_ui::files_ready(count);
            }
        });
    }

    fn send_clip(&self, machine: &str, clip: Clip) {
        if let Some(client) = self.clients.get(machine) {
            let conn = client.conn.clone();
            tokio::spawn(async move { clip::send(&conn, &clip).await });
        }
    }

    /// Entrega a `machine` a última cópia que ela ainda não tem (veio de outra máquina, talvez a dois saltos).
    fn deliver_relay(&mut self, machine: &str) {
        if let Some(clip) = self.relay.pending_for(machine) {
            if machine == self.home {
                self.write_home(clip);
            } else {
                self.send_clip(machine, clip);
            }
        }
    }

    /// Solta tudo no cliente e pede o clipboard dele (só vem se mudou).
    fn leave(&mut self, machine: &str) {
        if let Some(client) = self.clients.get(machine) {
            client.send(Control::Leave);
            client.send(Control::ClipboardPull);
        }
    }

    /// Relê o layout salvo (o editor ou outra conexão pode tê-lo mudado), aplica a casa real e os clientes
    /// conectados, grava e atualiza o roteador. Única porta de entrada: nenhum caminho perde um cliente conectado.
    fn rebuild_layout(&mut self) {
        self.layout =
            rebuild(&read_saved(&self.layout_path), &self.home, &os::home_monitors(), &self.connected_monitors());
        if let Err(error) = save_layout(&self.layout_path, &self.layout) {
            log(&format!("failed to save layout: {error}"));
        }
        self.refresh_router();
    }

    /// Telas da casa movidas no editor: o Windows passa a usar a mesma arrumação, e o layout salvo é
    /// deslocado para bater com as coordenadas reais (a principal fica em 0,0).
    fn apply_home_arrangement(&self) {
        let Some(plan) = home_arrangement(&read_saved(&self.layout_path), &self.home, &os::home_monitors()) else {
            return;
        };
        if !plan.positions.is_empty() {
            if let Err(error) = os::set_monitor_positions(&plan.positions) {
                log(&format!("failed to rearrange this computer's screens: {error}"));
                return;
            }
            log("this computer's screens were rearranged to match the layout");
        }
        if let Err(error) = save_layout(&self.layout_path, &plan.layout) {
            log(&format!("failed to save layout: {error}"));
        }
    }

    /// Abre o editor (um por vez) e recarrega o layout quando ele fechar.
    fn open_editor(&mut self) {
        if self.editor_open.swap(true, Ordering::AcqRel) {
            return;
        }
        let editor = std::env::current_exe().ok().and_then(|exe| exe.parent().map(|dir| dir.join(EDITOR)));
        let Some(editor) = editor.filter(|path| path.exists()) else {
            log("screen editor not installed");
            self.editor_open.store(false, Ordering::Release);
            return;
        };
        // Telas presentes agora: o editor usa para descartar as fantasmas (máquina ou tela que não volta mais).
        let connected = connected_view(&self.layout, &self.home, &self.connected_monitors())
            .monitores
            .iter()
            .map(|m| m.id.clone())
            .collect::<Vec<_>>()
            .join(",");
        let (layout, tx, open, home) =
            (self.layout_path.clone(), self.tx.clone(), self.editor_open.clone(), self.home.clone());
        tokio::task::spawn_blocking(move || {
            let child = std::process::Command::new(&editor)
                .arg("--layout")
                .arg(&layout)
                .arg("--home")
                .arg(&home)
                .arg("--connected")
                .arg(&connected)
                .stdout(std::process::Stdio::piped())
                .spawn();
            match child {
                Ok(mut child) => {
                    // Cada "saved" do editor recarrega o layout sem esperar ele fechar. Thread à parte: se um
                    // processo do WebView2 herdar o pipe, o EOF atrasa, mas o fim do editor não depende dele.
                    if let Some(out) = child.stdout.take() {
                        let tx = tx.clone();
                        std::thread::spawn(move || {
                            for line in std::io::BufRead::lines(std::io::BufReader::new(out)).map_while(Result::ok) {
                                // Linhas do editor: "saved" recarrega o layout; "identify" pede os números nas telas.
                                let _ = match line.trim() {
                                    "saved" => tx.send(Msg::LayoutEdited),
                                    "identify" => tx.send(Msg::Identify),
                                    _ => Ok(()),
                                };
                            }
                        });
                    }
                    let _ = child.wait();
                    let _ = tx.send(Msg::LayoutEdited);
                }
                Err(error) => log(&format!("failed to open the editor: {error}")),
            }
            open.store(false, Ordering::Release);
        });
    }

    /// "Identificar telas": número em cada monitor das máquinas conectadas, a casa incluída. A numeração segue
    /// `screen_numbers` sobre as telas conectadas (as ausentes não aparecem no editor, então não ganham número).
    fn identify_screens(&self) {
        let view = connected_view(&self.layout, &self.home, &self.connected_monitors());
        let mut per_machine: HashMap<&str, Vec<(String, u32)>> = HashMap::new();
        for (monitor, number) in screen_numbers(&view) {
            per_machine.entry(monitor.machine.as_str()).or_default().push((native_id(&monitor.id).into(), number));
        }
        if let Some(local) = per_machine.get(self.home.as_str()) {
            crate::platform::show_identify(local);
        }
        for (machine, client) in &self.clients {
            if let Some(screens) = per_machine.get(machine.as_str()) {
                client.send(Control::Identify { screens: screens.clone() });
            }
        }
    }

    fn connected_monitors(&self) -> Vec<(String, Vec<MonitorInfo>)> {
        self.clients.iter().map(|(name, c)| (name.clone(), c.monitors.clone())).collect()
    }

    fn refresh_router(&mut self) {
        let connected = connected_view(&self.layout, &self.home, &self.connected_monitors());
        self.router.set_layout(connected, self.layout.clone());
        // Layout completo, não só o das conectadas: a barreira de quem desconecta fica, e reconectar não mexe nela.
        // Trocar barreira logo depois de ligar a captura derrubou o gnome-shell 46 (SIGSEGV): nada de troca a cada
        // Hello; ela só acontece quando o layout muda de verdade (lado, editor).
        os::set_neighbors(&self.layout, &self.home);
        self.update_window_arrows();
        self.update_tray();
    }

    /// Ctrl+Alt+Shift+N ou item N do menu: N-ésima máquina da esquerda para a direita (casa incluída).
    fn jump(&mut self, n: u8) {
        if self.paused {
            return;
        }
        let order = machines_in_order(&self.layout);
        let Some(target) = (n as usize).checked_sub(1).and_then(|i| order.get(i)).cloned() else { return };
        if target != self.home && !self.clients.contains_key(&target) {
            return;
        }
        let action = self.router.jump_to(&target);
        self.apply(action);
    }

    /// Ctrl+Alt+Shift+Enter: leva a janela ativa ao outro computador, ou a devolve se for um espelho. Com o cursor
    /// num cliente, a janela é a dele e vem para cá. Com uma seta, só se houver destino naquele lado.
    fn move_window(&self, direction: Option<Direction>) {
        if self.paused {
            return;
        }
        let toward = direction.map(|direction| self.window_target(direction));
        if toward == Some(None) {
            return log("window: no computer on that side takes windows");
        }
        if let Some(client) = self.focused() {
            if client.windows {
                client.send(Control::WindowTake);
            } else {
                log("window: moving windows is off here or on the other computer (mousex windows on)");
            }
            return;
        }
        // Enter: o primeiro da esquerda que aceita; a seta é que escolhe o lado.
        // shortcut: um espelho ativo volta sempre à origem dele, mesmo que a seta aponte para um terceiro computador;
        // levar de um cliente a outro exigiria repassar o stream por aqui.
        let target = toward
            .unwrap_or_else(|| machines_in_order(&self.layout).into_iter().find(|machine| self.takes_windows(machine)))
            .and_then(|machine| self.clients.get(&machine))
            .map(|client| client.conn.clone());
        crate::window::toggle(target, &self.home);
    }

    fn takes_windows(&self, machine: &str) -> bool {
        self.clients.get(machine).is_some_and(|client| client.windows)
    }

    /// Para onde a seta leva a janela ativa do computador em uso. De um cliente, ela só pode vir para cá.
    fn window_target(&self, direction: Direction) -> Option<String> {
        match &self.remote {
            Some(from) if self.takes_windows(from) => {
                machine_toward(&self.layout, from, direction, |machine| machine == self.home)
            }
            Some(_) => None,
            None => machine_toward(&self.layout, &self.home, direction, |machine| self.takes_windows(machine)),
        }
    }

    /// As setas sem destino (ou com o compartilhamento pausado) continuam sendo do programa em uso.
    fn update_window_arrows(&self) {
        let has_target = |direction: &Direction| !self.paused && self.window_target(*direction).is_some();
        crate::window::set_arrows(Direction::ALL.into_iter().filter(has_target));
    }

    /// Usuário ativo há pouco: esta máquina e as outras não bloqueiam a tela por inatividade.
    /// Quando ele sai, ninguém é mantido acordado e cada uma bloqueia no seu tempo normal.
    fn keep_others_awake(&mut self) {
        if let Some(machine) = &self.remote {
            // Rastro para o caso de o cursor "travar" no outro computador: mostra se a entrada ainda chegava.
            log(&format!("on {machine}: {} moves and {} keys in the last 30 s", self.remote_moves, self.remote_keys));
        }
        (self.remote_moves, self.remote_keys) = (0, 0);
        if self.session_locked || self.last_input.elapsed() > ACTIVE_WINDOW {
            return;
        }
        // No Linux isto chama o X11 e o gdbus, que podem demorar: nunca no loop que roteia o mouse.
        static AWAKE: AtomicBool = AtomicBool::new(false);
        if !AWAKE.swap(true, Ordering::AcqRel) {
            tokio::task::spawn_blocking(|| {
                os::keep_awake();
                AWAKE.store(false, Ordering::Release);
            });
        }
        for client in self.clients.values() {
            client.send(Control::Activity);
        }
    }

    /// Pinga os clientes e reconecta quem parou de receber ou aplicar a entrada: ele volta sozinho em ~1 s, sem
    /// reiniciar o agente (no GNOME reiniciar pede de novo a permissão de capturar teclado e mouse).
    fn watch_clients(&mut self) {
        // No Linux, se este loop parar com o cursor fora, a captura devolve teclado e mouse ao desktop.
        os::server_alive();
        let now = Instant::now();
        let server_paused = now.saturating_duration_since(self.last_watch) > PING_INTERVAL * 2;
        self.last_watch = now;
        for (machine, client) in &mut self.clients {
            if server_paused {
                client.watch.rearm(now);
            } else if let Some(reason) = client.watch.stalled(now) {
                log(&format!("{machine} {reason}; reconnecting it"));
                client.watch = Watch::default();
                client.conn.close(0u32.into(), b"sem resposta");
                continue;
            }
            let n = client.watch.ping(client.seq);
            client.send(Control::Ping { n });
        }
    }

    fn update_tray(&self) {
        let machines = machines_in_order(&self.layout)
            .into_iter()
            .map(|name| {
                let version = match self.clients.get(&name) {
                    Some(client) => client.version.clone(),
                    None if name == self.home => Some(mousex_core::proto::VERSION.into()),
                    None => None,
                };
                let connected = name == self.home || self.clients.contains_key(&name);
                (name, connected, version)
            })
            .collect();
        os::set_tray_status(TrayStatus {
            machines,
            active: !self.clients.is_empty(),
            paused: self.paused,
            locked: self.router.locked(),
            portuguese: mousex_core::i18n::lang() == mousex_core::i18n::Lang::Pt,
        });
    }
}

fn button_to_u8(button: Button) -> u8 {
    match button {
        Button::Left => 0,
        Button::Right => 1,
        Button::Middle => 2,
        Button::X1 => 3,
        Button::X2 => 4,
    }
}

/// Layout como está no disco; ausente ou ilegível vira vazio (a casa entra na reconstrução).
pub(crate) fn read_saved(path: &Path) -> ScreenLayout {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<ScreenLayout>(&bytes).ok())
        .unwrap_or(ScreenLayout { monitores: Vec::new() })
}

pub(crate) fn save_layout(path: &Path, layout: &ScreenLayout) -> io::Result<()> {
    let body = serde_json::to_vec_pretty(layout).map_err(io::Error::other)?;
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, body)?;
    std::fs::rename(temp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(fingerprint: &str, name: &str) -> PeerRecord {
        PeerRecord { fingerprint: fingerprint.into(), name: name.into() }
    }

    #[test]
    fn identidade_vem_do_pareamento_nao_do_hello() {
        let peers = [record("fp-win2", "win2"), record("fp-mac", "mac")];
        assert_eq!(bound_name(&peers, "fp-win2", "win2"), Some("win2".into()));
        assert_eq!(bound_name(&peers, "fp-win2", "mac"), Some("win2".into()), "hello mentiroso não troca a identidade");
        assert_eq!(bound_name(&peers, "fp-desconhecido", "win2"), None);
    }

    #[test]
    fn nome_novo_nao_colide_com_pareado() {
        let peers = [record("fp-win2", "win2"), record("fp-x", "win2-2")];
        assert_eq!(unique_name(&peers, "win2", "DESKTOP"), "win2-3");
        assert_eq!(unique_name(&peers, "mac", "DESKTOP"), "mac");
        assert_eq!(unique_name(&peers, "DESKTOP", "DESKTOP"), "DESKTOP-2", "nome da casa é reservado");
    }

    #[test]
    fn so_bloqueio_pedido_pelo_usuario_bloqueia_as_outras() {
        assert!(user_locked(Duration::from_secs(1)), "Win+L: teclas acabaram de ser apertadas");
        assert!(!user_locked(Duration::from_secs(300)), "inatividade: usuário pode estar no teclado do Mac");
    }

    #[test]
    fn recusa_e_lembrada_por_um_tempo() {
        let start = std::time::Instant::now();
        let mut memory = Rejections::default();
        assert!(!memory.recent("fp", start));
        memory.reject("fp", start);
        assert!(memory.recent("fp", start + Duration::from_secs(60)));
        assert!(!memory.recent("fp", start + REJECTION_MEMORY + Duration::from_secs(1)));
        assert!(!memory.recent("outro", start));
    }

    #[test]
    fn vigia_so_reconecta_quem_ja_respondeu_e_parou() {
        let start = Instant::now();
        let mut watch = Watch::default();
        watch.ping(0);
        assert_eq!(watch.stalled(start + Duration::from_secs(60)), None, "versão antiga nunca responde: sem vigia");
        let n = watch.ping(10);
        watch.pong(start, n, 10);
        assert_eq!(watch.stalled(start + SILENCE - Duration::from_secs(1)), None);
        assert!(watch.stalled(start + SILENCE).is_some_and(|reason| reason.starts_with("stopped answering")));
    }

    #[test]
    fn vigia_nota_movimento_parado_em_duas_respostas_seguidas() {
        let now = Instant::now();
        let mut watch = Watch::default();
        let n = watch.ping(500);
        watch.pong(now, n, 300);
        assert_eq!(watch.stalled(now), None, "uma resposta atrás pode ser só uma rajada");
        let n = watch.ping(900);
        watch.pong(now, n, 300);
        assert_eq!(watch.stalled(now).as_deref(), Some("stopped applying the mouse motion"));
        let n = watch.ping(900);
        watch.pong(now, n, 905);
        assert_eq!(watch.stalled(now), None, "aplicou até movimento enviado depois do ping");
    }

    #[test]
    fn log_de_barreira_sai_uma_vez_por_segundo_e_conta_o_que_omitiu() {
        let start = Instant::now();
        let mut throttle = LogThrottle::default();
        assert_eq!(throttle.take(start), Some(0), "a primeira sempre sai");
        for ms in [10, 200, 999] {
            assert_eq!(throttle.take(start + Duration::from_millis(ms)), None);
        }
        assert_eq!(throttle.take(start + Duration::from_secs(1)), Some(3), "diz quantas ficaram de fora");
        assert_eq!(throttle.take(start + Duration::from_secs(5)), Some(0), "sem omitidas, sem contagem");
    }

    #[test]
    fn vigia_nao_derruba_quem_perdeu_datagramas_e_o_usuario_parou() {
        let now = Instant::now();
        let mut watch = Watch::default();
        // O cliente aplicou até 300 e os datagramas de 300 a 900 se perderam; depois ninguém mexe mais o mouse.
        let n = watch.ping(300);
        watch.pong(now, n, 300);
        for _ in 0..5 {
            let n = watch.ping(900);
            watch.pong(now, n, 300);
        }
        assert_eq!(watch.stalled(now), None, "sem movimento novo no intervalo a diferença congelada não conta");
    }

    #[test]
    fn vigia_nao_derruba_quem_ainda_aplica_mesmo_atrasado() {
        let now = Instant::now();
        let mut watch = Watch::default();
        let (mut sent, mut applied) = (1000u32, 300u32);
        for _ in 0..4 {
            let n = watch.ping(sent);
            watch.pong(now, n, applied);
            sent += 200;
            applied += 150;
        }
        assert_eq!(watch.stalled(now), None, "o movimento aplicado anda: está só atrás");
    }

    #[test]
    fn vigia_recomeca_a_espera_quando_o_proprio_servidor_parou() {
        let start = Instant::now();
        let mut watch = Watch::default();
        let n = watch.ping(0);
        watch.pong(start, n, 0);
        watch.lagging = 5;
        let later = start + SILENCE * 3;
        watch.rearm(later);
        assert_eq!(watch.stalled(later), None);
        assert!(watch.stalled(later + SILENCE).is_some(), "depois do rearme o silêncio volta a contar");
        let mut never = Watch::default();
        never.rearm(later);
        assert_eq!(never.answered, None, "quem nunca respondeu continua sem vigia");
    }

    #[test]
    fn vigia_nota_movimento_que_nao_sai_ate_em_cliente_antigo() {
        let now = Instant::now();
        let mut watch = Watch { unsent: MOTION_LAG + 1, ..Watch::default() };
        assert!(watch.stalled(now).is_some_and(|reason| reason.starts_with("is not getting the mouse motion")));
        watch.ping(0);
        assert_eq!(watch.stalled(now), None, "cada ping começa a conta de novo");
    }

    #[tokio::test]
    async fn porta_ainda_presa_pelo_agente_anterior_e_esperada() {
        let held = std::net::UdpSocket::bind(("127.0.0.1", 0)).expect("porta");
        let port = held.local_addr().expect("endereço").port();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            drop(held);
        });
        let socket = bind_with_retry(|| std::net::UdpSocket::bind(("127.0.0.1", port))).await;
        assert!(socket.is_ok(), "a porta foi liberada no meio da espera: {socket:?}");
    }
}
