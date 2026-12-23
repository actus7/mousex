//! Mac: um processo filho consegue Gravação de Tela e Acessibilidade em nome do pai (como `mousex-window` em nome
//! do `mousex-agent`)? E quanto tempo a captura e a codificação levam?
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::{
    define_class, msg_send,
    rc::Retained,
    runtime::{NSObject, ProtocolObject},
    AnyThread, MainThreadMarker, MainThreadOnly,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSTextField, NSWindow, NSWindowStyleMask,
};
use objc2_core_foundation::{kCFBooleanFalse, kCFBooleanTrue, CFNumber, CFRetained, CFString, CFType};
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_core_media::{kCMVideoCodecType_H264, CMClock, CMSampleBuffer, CMTime};
use objc2_foundation::{NSDate, NSError, NSObjectProtocol, NSPoint, NSRect, NSRunLoop, NSSize, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamOutput, SCStreamOutputType, SCWindow,
};
use objc2_video_toolbox::{
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_MaxFrameDelayCount, kVTCompressionPropertyKey_RealTime, VTCompressionSession,
    VTEncodeInfoFlags, VTSessionSetProperty,
};
use std::{
    ffi::c_void,
    ptr::{null_mut, NonNull},
    sync::{mpsc, Mutex, OnceLock},
    time::{Duration, Instant},
};

const WIDTH: f64 = 1200.0;
const HEIGHT: f64 = 800.0;
/// Retina: a captura sai no dobro dos pontos.
const SCALE: usize = 2;

static CAPTURED: Mutex<Vec<f64>> = Mutex::new(Vec::new());
static ENCODED: Mutex<Vec<f64>> = Mutex::new(Vec::new());
static BYTES: Mutex<(usize, usize)> = Mutex::new((0, 0));

struct Session(CFRetained<VTCompressionSession>);
// SAFETY: o VideoToolbox aceita quadros de qualquer thread; aqui só a fila da captura usa a sessão.
unsafe impl Send for Session {}
unsafe impl Sync for Session {}
static SESSION: OnceLock<Session> = OnceLock::new();

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

fn age_ms(since: CMTime) -> f64 {
    // SAFETY: relógio do sistema, sem parâmetros.
    unsafe {
        let now = CMClock::host_time_clock().time();
        (now.seconds() - since.seconds()) * 1000.0
    }
}

pub fn permissions(who: &str) {
    println!(
        "{who}: Gravação de Tela {}, Acessibilidade {}",
        CGPreflightScreenCaptureAccess(),
        // SAFETY: sem parâmetros.
        unsafe { AXIsProcessTrusted() }
    );
}

/// Faz o papel do agente: não pede nada, só inicia o outro binário.
pub fn parent(child: &str) {
    permissions("pai");
    match std::process::Command::new(child).arg("mac-filho").status() {
        Ok(status) => println!("filho terminou: {status}"),
        Err(error) => println!("filho não iniciou: {error}"),
    }
}

define_class!(
    // SAFETY: NSObject não impõe regras de herança; sem Drop.
    #[unsafe(super(NSObject))]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn output(&self, _stream: &SCStream, sample: &CMSampleBuffer, _kind: SCStreamOutputType) {
            // SAFETY: amostra válida durante a chamada; quadros sem imagem (tela parada) são pulados.
            unsafe {
                let Some(image) = sample.image_buffer() else { return };
                let time = sample.presentation_time_stamp();
                CAPTURED.lock().unwrap().push(age_ms(time));
                if let Some(Session(session)) = SESSION.get() {
                    let status = session.encode_frame(&image, time, CMTime::new(1, 60), None, null_mut(), null_mut());
                    if status != 0 {
                        println!("codificar falhou: {status}");
                    }
                }
            }
        }
    }
);

impl Output {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(());
        // SAFETY: init padrão de NSObject.
        unsafe { msg_send![super(this), init] }
    }
}

unsafe extern "C-unwind" fn encoded(
    _: *mut c_void,
    _: *mut c_void,
    status: i32,
    _: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    // SAFETY: o VideoToolbox entrega uma amostra válida quando não há erro.
    let Some(sample) = (unsafe { sample.as_ref() }).filter(|_| status == 0) else { return };
    let (time, size) = unsafe { (sample.presentation_time_stamp(), sample.total_sample_size()) };
    ENCODED.lock().unwrap().push(age_ms(time));
    let mut bytes = BYTES.lock().unwrap();
    *bytes = (bytes.0 + size, bytes.1.max(size));
}

fn encoder(width: usize, height: usize) -> Result<Session, i32> {
    let mut raw: *mut VTCompressionSession = null_mut();
    // SAFETY: ponteiro de saída local; o retorno é dono de uma referência (regra Create).
    unsafe {
        let status = VTCompressionSession::create(
            None,
            width as i32,
            height as i32,
            kCMVideoCodecType_H264,
            None,
            None,
            None,
            Some(encoded),
            null_mut(),
            NonNull::from(&mut raw),
        );
        let session = NonNull::new(raw).filter(|_| status == 0).ok_or(status)?;
        let session = CFRetained::from_raw(session);
        let bitrate = CFNumber::new_i64((width * height * 12).clamp(8_000_000, 60_000_000) as i64);
        let zero = CFNumber::new_i64(0);
        let settings: [(&CFString, &CFType); 4] = [
            (kVTCompressionPropertyKey_RealTime, kCFBooleanTrue.unwrap()),
            (kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse.unwrap()),
            (kVTCompressionPropertyKey_MaxFrameDelayCount, &zero),
            (kVTCompressionPropertyKey_AverageBitRate, &bitrate),
        ];
        for (key, value) in settings {
            let status = VTSessionSetProperty(&session, key, Some(value));
            if status != 0 {
                println!("ajuste recusado {key}: {status}");
            }
        }
        session.prepare_to_encode_frames();
        Ok(Session(session))
    }
}

/// Janela do próprio teste entre as que o ScreenCaptureKit oferece.
fn find(number: u32) -> Result<Retained<SCWindow>, String> {
    struct Found(Result<Retained<SCWindow>, String>);
    // SAFETY: objeto imutável, só passa da fila do sistema para a thread principal.
    unsafe impl Send for Found {}
    let (tx, rx) = mpsc::channel();
    let block = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        // SAFETY: um dos dois ponteiros vem preenchido e vale durante o bloco.
        let found = unsafe {
            match (content.as_ref(), error.as_ref()) {
                (Some(content), _) => content
                    .windows()
                    .iter()
                    .find(|w| w.windowID() == number)
                    .ok_or_else(|| "a janela de teste não apareceu na lista".to_string()),
                (None, Some(error)) => Err(error.localizedDescription().to_string()),
                _ => Err("sem resposta".into()),
            }
        };
        let _ = tx.send(Found(found));
    });
    // SAFETY: o bloco é copiado pelo sistema.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true, true, &block,
        )
    };
    rx.recv_timeout(Duration::from_secs(10)).map_err(|_| "o sistema não respondeu em 10 s".to_string())?.0
}

fn percentile(values: &Mutex<Vec<f64>>, p: f64) -> f64 {
    let mut values = values.lock().unwrap().iter().copied().skip(30).collect::<Vec<_>>();
    values.sort_by(f64::total_cmp);
    values.get(((values.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or(f64::NAN)
}

pub fn child() -> Result<(), String> {
    permissions("filho");
    if !CGPreflightScreenCaptureAccess() {
        CGRequestScreenCaptureAccess();
        println!("PEDIDO: autorize o item que apareceu em Ajustes > Privacidade e Segurança > Gravação de Tela.");
        println!("        Anote o NOME que aparece na lista: é a resposta do teste. Depois rode de novo.");
        return Ok(());
    }
    let mtm = MainThreadMarker::new().ok_or("fora da thread principal")?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let frame = NSRect::new(NSPoint::new(40.0, 40.0), NSSize::new(WIDTH, HEIGHT));
    // SAFETY: thread principal; a janela não se libera sozinha ao fechar.
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            frame,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    // SAFETY: como acima.
    unsafe { window.setReleasedWhenClosed(false) };
    window.setBackgroundColor(Some(&NSColor::whiteColor()));
    let label = NSTextField::wrappingLabelWithString(&NSString::from_str(""), mtm);
    label.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WIDTH, HEIGHT)));
    window.setContentView(Some(&label));
    window.orderFrontRegardless();
    let turn = |seconds: f64| NSRunLoop::currentRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(seconds));
    turn(0.5);

    let target = find(window.windowNumber() as u32)?;
    let (width, height) = (WIDTH as usize * SCALE, HEIGHT as usize * SCALE);
    let _ = SESSION.set(encoder(width, height).map_err(|status| format!("codificador: {status}"))?);
    let output = Output::new();
    let queue: DispatchRetained<DispatchQueue> = DispatchQueue::new("mousex.spike", None);
    // SAFETY: objetos vivos até o fim da função; `BGRA` é um formato aceito.
    let stream = unsafe {
        let filter = SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &target);
        let config = SCStreamConfiguration::new();
        config.setWidth(width);
        config.setHeight(height);
        config.setMinimumFrameInterval(CMTime::new(1, 60));
        config.setPixelFormat(u32::from_be_bytes(*b"BGRA"));
        config.setShowsCursor(false);
        config.setQueueDepth(3);
        let stream = SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), &filter, &config, None);
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
            .map_err(|e| e.localizedDescription().to_string())?;
        let started = RcBlock::new(|error: *mut NSError| {
            if let Some(error) = error.as_ref() {
                println!("captura não começou: {}", error.localizedDescription());
            }
        });
        stream.startCaptureWithCompletionHandler(Some(&started));
        stream
    };
    println!("captura {width}x{height} por 6 s");
    let (start, mut n) = (Instant::now(), 0u32);
    while start.elapsed() < Duration::from_secs(6) {
        n += 1;
        let text: String =
            (0..40).map(|i| format!("{:05} fn exemplo_{i}(valor: u32) -> Result<(), Erro>\n", n + i)).collect();
        label.setStringValue(&NSString::from_str(&text));
        turn(1.0 / 60.0);
    }
    let elapsed = start.elapsed().as_secs_f64();
    // SAFETY: encerra a captura; o processo termina logo depois.
    unsafe { stream.stopCaptureWithCompletionHandler(None) };
    turn(0.3);
    let (bytes, largest) = *BYTES.lock().unwrap();
    println!("quadros capturados {}, codificados {}", CAPTURED.lock().unwrap().len(), ENCODED.lock().unwrap().len());
    println!(
        "tela -> captura: mediana {:.1} ms, p95 {:.1} ms",
        percentile(&CAPTURED, 0.5),
        percentile(&CAPTURED, 0.95)
    );
    println!(
        "tela -> codificado: mediana {:.1} ms, p95 {:.1} ms",
        percentile(&ENCODED, 0.5),
        percentile(&ENCODED, 0.95)
    );
    println!("{:.1} Mbit/s, maior quadro {} KB", bytes as f64 * 8.0 / elapsed / 1e6, largest / 1024);
    Ok(())
}
