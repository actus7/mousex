//! Levar janelas entre computadores: inicia o `mousex-window` e repassa os bytes entre ele e um stream próprio da
//! conexão. Quem tem a janela abre o stream; o protocolo dentro dele é do `mousex_core::window`, e aqui só passa.
//! Uma janela só sai daqui por gesto do usuário (atalho): o outro computador não tem como pedir uma.
// Fora do Windows só existem as respostas "não disponível"; o resto compila igual para os testes rodarem.
#![cfg_attr(not(windows), allow(dead_code, unused_imports))]
use crate::{
    config::{Config, data_dir},
    log,
};
use mousex_core::{Direction, window::PREAMBLE};
use std::{
    collections::HashSet,
    io::{Read, Write},
    sync::{
        LazyLock, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, Semaphore, mpsc};

pub const HELPER: &str = if cfg!(windows) { "mousex-window.exe" } else { "mousex-window" };
/// Janelas abertas ao mesmo tempo (as que saíram e as que chegaram).
const MAX_WINDOWS: usize = 8;
const CHUNK: usize = 64 * 1024;
/// Pedaços à espera entre a rede e o auxiliar: pouco, para o atraso não se acumular aqui.
const QUEUE: usize = 4;
const PREAMBLE_TIMEOUT: Duration = Duration::from_secs(5);
/// Tempo para o auxiliar devolver a janela e sair depois que a ligação acaba.
const GRACE: Duration = Duration::from_secs(5);

/// Vagas de `MAX_WINDOWS`; cada uma volta sozinha quando a janela fecha.
static SLOTS: Semaphore = Semaphore::const_new(MAX_WINDOWS);
/// Compartilhamento pausado no menu: nenhuma janela vai nem vem.
static PAUSED: AtomicBool = AtomicBool::new(false);
static STOP: Notify = Notify::const_new();
/// Janelas daqui que estão em outro computador.
static AWAY: LazyLock<Mutex<HashSet<isize>>> = LazyLock::new(Mutex::default);

/// Marca uma janela como fora, uma vez só: duas cópias da mesma disputariam a posição e a visibilidade dela.
struct Away(isize);

impl Away {
    fn mark(window: isize) -> Option<Self> {
        AWAY.lock().unwrap_or_else(PoisonError::into_inner).insert(window).then(|| Self(window))
    }
}

impl Drop for Away {
    fn drop(&mut self) {
        AWAY.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.0);
    }
}

/// "Pausar compartilhamento": as janelas em uso voltam para os seus computadores.
pub fn set_paused(paused: bool) {
    PAUSED.store(paused, Ordering::Release);
    if paused {
        STOP.notify_waiters();
    }
}

/// O cursor chegou a este computador ou foi para outro (ver `mousex_native::mirrors_in_use`).
pub fn cursor_here(here: bool) {
    #[cfg(windows)]
    mousex_native::mirrors_in_use(here);
    #[cfg(not(windows))]
    let _ = here;
}

/// Lados da mesa com um computador que recebe a janela ativa: só essas setas viram atalho.
pub fn set_arrows(directions: impl Iterator<Item = Direction>) {
    #[cfg(windows)]
    mousex_native::set_window_arrows(directions);
    #[cfg(not(windows))]
    let _ = directions;
}

/// O auxiliar em execução, seja como o agente (origem) ou como usuário comum (espelho).
struct Helper {
    stdin: Box<dyn Write + Send>,
    stdout: Box<dyn Read + Send>,
    stderr: Box<dyn Read + Send>,
    /// Espera o fim até o prazo; vencido, encerra à força.
    finish: Box<dyn FnOnce(Duration) + Send>,
}

#[cfg(windows)]
mod native {
    use super::{HELPER, Helper};
    use std::sync::{Mutex, PoisonError};
    use std::{
        io,
        os::windows::process::CommandExt,
        path::PathBuf,
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    /// Um início por vez: os pipes de um auxiliar não podem ser herdados pelo outro, que os manteria abertos.
    static STARTING: Mutex<()> = Mutex::new(());

    pub fn path() -> Option<PathBuf> {
        let path = std::env::current_exe().ok()?.with_file_name(HELPER);
        path.exists().then_some(path)
    }

    fn missing() -> io::Error {
        io::Error::other(format!("{HELPER} is not installed"))
    }

    /// Origem: com os direitos do agente, para também servir a janelas de programas de administrador.
    pub fn share(window: isize, machine: &str) -> io::Result<Helper> {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _one = STARTING.lock().unwrap_or_else(PoisonError::into_inner);
        let mut child = Command::new(path().ok_or_else(missing)?)
            .args(["share", &window.to_string(), machine])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(io::Error::other("the window helper has no pipes"));
        };
        let finish = move |limit: Duration| {
            let end = Instant::now() + limit;
            while Instant::now() < end {
                if !matches!(child.try_wait(), Ok(None)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
        };
        Ok(Helper {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            stderr: Box::new(stderr),
            finish: Box::new(finish),
        })
    }

    /// Espelho: como usuário comum, porque interpreta vídeo vindo de outra máquina.
    pub fn view() -> io::Result<Helper> {
        let _one = STARTING.lock().unwrap_or_else(PoisonError::into_inner);
        let mut child = mousex_native::spawn_standard(&path().ok_or_else(missing)?, "view")?;
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(io::Error::other("the window helper has no pipes"));
        };
        let finish = move |limit| {
            if !child.wait(limit) {
                child.kill();
            }
        };
        Ok(Helper {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            stderr: Box::new(stderr),
            finish: Box::new(finish),
        })
    }
}

/// Ligado pelo usuário e com o auxiliar instalado (o atualizador antigo não o copia).
pub fn enabled() -> bool {
    #[cfg(windows)]
    let installed = native::path().is_some();
    #[cfg(not(windows))]
    let installed = false;
    installed && Config::load(&data_dir()).is_some_and(|config| config.window_sharing)
}

/// Atalho: devolve o espelho ativo; senão leva a janela ativa por `conn` (`None`: ninguém do outro lado aceita).
#[cfg(windows)]
pub fn toggle(conn: Option<quinn::Connection>, machine: &str) {
    let Some(window) = mousex_native::active_window() else { return log("window: no active window to move") };
    if mousex_native::give_back_mirror(window) {
        return log("window: giving the active one back");
    }
    if PAUSED.load(Ordering::Acquire) {
        return log("window: sharing is paused");
    }
    let Some(conn) = conn.filter(|_| enabled()) else {
        return log("window: moving windows is off here or on the other computer (mousex windows on)");
    };
    let machine = machine.to_string();
    tokio::spawn(async move {
        log("window: moving the active one to the other computer");
        match send(&conn, window, &machine).await {
            Ok(()) => log("window: back from the other computer"),
            Err(error) => log(&format!("window: could not move it: {error}")),
        }
    });
}

/// Mostra `window` no outro computador até ela voltar ou fechar.
#[cfg(windows)]
async fn send(conn: &quinn::Connection, window: isize, machine: &str) -> std::io::Result<()> {
    let _away = Away::mark(window).ok_or_else(|| std::io::Error::other("it is already there"))?;
    let _slot = SLOTS.try_acquire().map_err(|_| std::io::Error::other("too many windows open"))?;
    let (mut send, recv) = conn.open_bi().await.map_err(std::io::Error::other)?;
    send.write_all(&PREAMBLE).await?;
    relay(native::share(window, machine)?, send, recv).await;
    // Se o auxiliar caiu, a janela não pode ficar invisível.
    mousex_native::show_window(window);
    Ok(())
}

#[cfg(not(windows))]
pub fn toggle(_: Option<quinn::Connection>, _: &str) {
    log("window: moving windows is only available on Windows for now");
}

/// Janelas que chegam do outro computador, até a conexão acabar. Desligado aqui, o stream é recusado.
#[cfg(windows)]
pub async fn receive(conn: quinn::Connection) {
    while let Ok((mut send, mut recv)) = conn.accept_bi().await {
        tokio::spawn(async move {
            let mut preamble = [0u8; PREAMBLE.len()];
            let read = tokio::time::timeout(PREAMBLE_TIMEOUT, recv.read_exact(&mut preamble)).await;
            let slot = SLOTS.try_acquire();
            if !matches!(read, Ok(Ok(())))
                || preamble != PREAMBLE
                || slot.is_err()
                || !enabled()
                || PAUSED.load(Ordering::Acquire)
            {
                let _ = (send.reset(0u32.into()), recv.stop(0u32.into()));
                return log("window: refused one from the other computer");
            }
            match native::view() {
                Ok(helper) => {
                    log("window: showing one from the other computer");
                    relay(helper, send, recv).await;
                    log("window: closed the one from the other computer");
                }
                Err(error) => {
                    let _ = (send.reset(0u32.into()), recv.stop(0u32.into()));
                    log(&format!("window: could not show it: {error}"));
                }
            }
        });
    }
}

#[cfg(not(windows))]
pub async fn receive(_: quinn::Connection) {}

/// Repassa os bytes nos dois sentidos até um dos lados acabar, e espera o auxiliar sair.
async fn relay(helper: Helper, mut send: quinn::SendStream, mut recv: quinn::RecvStream) {
    let Helper { mut stdin, mut stdout, mut stderr, finish } = helper;
    // Abaixo de teclas e controle, acima das cópias de arquivos.
    let _ = send.set_priority(-1);
    // Leitura e escrita dos pipes são bloqueantes: cada uma na sua thread, ligada por um canal curto.
    let (from_helper, mut outgoing) = mpsc::channel::<Vec<u8>>(QUEUE);
    std::thread::spawn(move || {
        let mut buffer = vec![0u8; CHUNK];
        while let Ok(length @ 1..) = stdout.read(&mut buffer) {
            if from_helper.blocking_send(buffer[..length].to_vec()).is_err() {
                break;
            }
        }
    });
    let (to_helper, mut incoming) = mpsc::channel::<Vec<u8>>(QUEUE);
    std::thread::spawn(move || {
        while let Some(bytes) = incoming.blocking_recv() {
            if stdin.write_all(&bytes).and_then(|()| stdin.flush()).is_err() {
                break;
            }
        }
        // Soltar o stdin é o aviso de fim: o auxiliar devolve a janela e sai.
    });
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.by_ref().take(CHUNK as u64).read_to_string(&mut text);
        text.lines().filter(|line| !line.trim().is_empty()).for_each(|line| log(&format!("window: {line}")));
        // Continua esvaziando: um pipe cheio travaria o auxiliar.
        let _ = std::io::copy(&mut stderr, &mut std::io::sink());
    });
    let network = tokio::spawn(async move {
        while let Ok(Some(chunk)) = recv.read_chunk(CHUNK, true).await {
            if to_helper.send(chunk.bytes.to_vec()).await.is_err() {
                break;
            }
        }
    });
    let stop = network.abort_handle();
    let up = async {
        while let Some(bytes) = outgoing.recv().await {
            if send.write_all(&bytes).await.is_err() {
                break;
            }
        }
        // O auxiliar terminou (ou a rede caiu): nada mais entra nele.
        stop.abort();
        let _ = send.finish();
        // Espera a entrega: largar o stream cedo cortaria a última mensagem ("fechou" ou "voltou").
        let _ = tokio::time::timeout(GRACE, send.stopped()).await;
    };
    let ended = async {
        let _ = network.await;
        tokio::time::sleep(GRACE).await;
    };
    // A rede acabou e o auxiliar não saiu no prazo: `finish` encerra à força.
    tokio::select! { () = up => {}, () = ended => {}, () = STOP.notified() => {} }
    // Na pausa a rede segue viva: soltar a entrada do auxiliar é o que o faz devolver a janela.
    stop.abort();
    let _ = tokio::task::spawn_blocking(move || finish(GRACE)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use mousex_core::{identity::DeviceIdentity, net};
    use std::sync::{Arc, Mutex};

    async fn pair() -> (quinn::Connection, quinn::Connection, Vec<quinn::Endpoint>) {
        let root = std::env::temp_dir().join(format!("mousex-window-{}", rand::random::<u64>()));
        let host = DeviceIdentity::load_or_create(&root.join("host")).expect("host");
        let client = DeviceIdentity::load_or_create(&root.join("client")).expect("client");
        let server = net::server_endpoint(&host, 0).expect("server");
        let address = ([127, 0, 0, 1], server.local_addr().expect("addr").port()).into();
        let endpoint = net::client_endpoint(&client).expect("client");
        let (a, b) = tokio::join!(net::accept(&server), net::connect(&endpoint, address));
        std::fs::remove_dir_all(root).ok();
        let (a, b) = (a.expect("accept"), b.expect("connect"));
        // Os streams de controle vivem junto com a conexão no agente; aqui basta não fechá-los.
        std::mem::forget((a.control_tx, a.control_rx, b.control_tx, b.control_rx));
        (a.conn, b.conn, vec![server, endpoint])
    }

    /// Auxiliar de mentira: guarda o que recebe e, quando a entrada acaba, ainda manda `last`.
    fn fake(first: &[u8], last: &'static [u8], got: Arc<Mutex<Vec<u8>>>) -> Helper {
        let ((child_in, stdin), (stdout, mut child_out)) =
            (std::io::pipe().expect("in"), std::io::pipe().expect("out"));
        let first = first.to_vec();
        std::thread::spawn(move || {
            let mut child_in = child_in;
            child_out.write_all(&first).expect("primeiro");
            let mut buffer = [0u8; 1024];
            while let Ok(length @ 1..) = child_in.read(&mut buffer) {
                got.lock().expect("got").extend(&buffer[..length]);
                if buffer[..length].contains(&b'!') {
                    break;
                }
            }
            child_out.write_all(last).expect("último");
        });
        let stderr = Box::new(std::io::empty());
        Helper { stdin: Box::new(stdin), stdout: Box::new(stdout), stderr, finish: Box::new(|_| ()) }
    }

    #[tokio::test]
    async fn bytes_atravessam_nos_dois_sentidos_e_a_ultima_mensagem_chega() {
        let (a, b, _endpoints) = pair().await;
        let (source_got, mirror_got) = (Arc::default(), Arc::default());
        let big = vec![7u8; 300 * 1024];
        let source = {
            let helper = fake(&big, b"fechou", Arc::clone(&source_got));
            let (mut send, recv) = a.open_bi().await.expect("abrir");
            send.write_all(&PREAMBLE).await.expect("preâmbulo");
            tokio::spawn(relay(helper, send, recv))
        };
        let (send, mut recv) = b.accept_bi().await.expect("aceitar");
        let mut preamble = [0u8; 2];
        recv.read_exact(&mut preamble).await.expect("preâmbulo");
        assert_eq!(preamble, PREAMBLE);
        // O espelho pede o fim ("!"); a origem responde e sai; o espelho só acaba depois de receber tudo.
        let mirror = tokio::spawn(relay(fake(b"devolver!", b"", Arc::clone(&mirror_got)), send, recv));
        tokio::time::timeout(Duration::from_secs(8), async { tokio::join!(source, mirror) })
            .await
            .expect("travou")
            .0
            .expect("origem");
        assert_eq!(source_got.lock().expect("origem").as_slice(), b"devolver!");
        let got = mirror_got.lock().expect("espelho").clone();
        assert_eq!((got.len(), got.ends_with(b"fechou")), (big.len() + 6, true));
    }

    #[tokio::test]
    async fn queda_da_rede_avisa_o_auxiliar_pelo_fim_da_entrada() {
        let (a, b, _endpoints) = pair().await;
        let got = Arc::default();
        let (send, recv) = a.open_bi().await.expect("abrir");
        let task = tokio::spawn(relay(fake(b"video", b"voltou", Arc::clone(&got)), send, recv));
        let _ = b.accept_bi().await.expect("aceitar");
        b.close(0u32.into(), b"queda");
        tokio::time::timeout(Duration::from_secs(4), task).await.expect("não encerrou na queda").expect("relay");
    }

    /// Caminho inteiro com janela, auxiliares e rede cifrada de verdade. Precisa de uma sessão gráfica, do
    /// `mousex-window.exe` ao lado do executável de teste e de uma janela com o título em `MOUSEX_TEST_WINDOW`.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "abre janelas; ver o comentário"]
    async fn janela_real_vai_e_volta() {
        let title = std::env::var("MOUSEX_TEST_WINDOW").expect("MOUSEX_TEST_WINDOW");
        let window = mousex_native::find_window(None, Some(&title)).expect("janela de teste");
        let mirror = || mousex_native::find_window(Some("MouseXMirror"), None);
        assert!(enabled(), "sem o auxiliar ou desligado");
        let (a, b, _endpoints) = pair().await;
        tokio::spawn(receive(b));
        for pause in [false, true] {
            let conn = a.clone();
            let sending = tokio::spawn(async move { send(&conn, window, "teste").await });
            let limit = tokio::time::Instant::now() + Duration::from_secs(10);
            while mirror().is_none() {
                assert!(tokio::time::Instant::now() < limit, "o espelho não apareceu");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(!sending.is_finished(), "caiu sozinha");
            assert!(send(&a, window, "teste").await.is_err(), "a mesma janela não vai duas vezes");
            if pause {
                set_paused(true);
            } else {
                assert!(mousex_native::give_back_mirror(mirror().expect("espelho vivo")));
            }
            let ended = tokio::time::timeout(Duration::from_secs(4), sending).await;
            ended.expect("não voltou").expect("tarefa").expect("envio");
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(mirror().is_none(), "o espelho some (pausa: {pause})");
            assert!(mousex_native::find_window(None, Some(&title)).is_some(), "a janela real continua aberta");
        }
        set_paused(false);
    }
}
