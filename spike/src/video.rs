//! Captura uma janela própria (WGC), codifica e decodifica em H.264 (Media Foundation) e exibe (D3D11).
//! A janela desenha o número do quadro em 16 blocos; ler esse número depois de decodificar dá a latência real.
use std::{
    collections::HashMap,
    mem::ManuallyDrop,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};
macro_rules! trace { ($($t:tt)*) => { if std::env::var_os("TRACE").is_some() { eprintln!($($t)*) } } }
use windows::{
    core::{factory, w, Interface, Result, GUID, PCWSTR},
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::*,
        Graphics::{Direct3D::*, Direct3D11::*, Dxgi::Common::*, Dxgi::*, Gdi::*},
        Media::MediaFoundation::*,
        System::{
            Com::*,
            LibraryLoader::GetModuleHandleW,
            Variant::VARIANT,
            WinRT::{
                Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
                Graphics::Capture::IGraphicsCaptureItemInterop,
            },
        },
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
};

const BITS: u32 = 16;
const BLOCK: i32 = 32;
const FPS: u32 = 60;
type Painted = Arc<Mutex<HashMap<u16, Instant>>>;

fn window(title: PCWSTR, x: i32, y: i32, w: i32, h: i32) -> Result<HWND> {
    // SAFETY: classe registrada com procedimento padrão; strings estáticas.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(DefWindowProcWrap),
            hInstance: instance.into(),
            lpszClassName: w!("MouseXSpike"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("MouseXSpike"),
            title,
            WS_POPUP,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        // Atrás de todas: prova que a captura funciona com a janela coberta e não atrapalha quem usa o PC.
        SetWindowPos(hwnd, Some(HWND_BOTTOM), x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW)?;
        Ok(hwnd)
    }
}

#[allow(non_snake_case)]
unsafe extern "system" fn DefWindowProcWrap(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    DefWindowProcW(h, m, w, l)
}

/// Desenha o quadro `n`: código binário no topo e texto miúdo mudando, para dar trabalho ao codificador.
fn paint(hwnd: HWND, w: i32, h: i32, n: u16) {
    // SAFETY: DC obtido e devolvido aqui; pincéis de sistema não precisam ser apagados.
    unsafe {
        let dc = GetDC(Some(hwnd));
        let memory = CreateCompatibleDC(Some(dc));
        let bitmap = CreateCompatibleBitmap(dc, w, h);
        let before = SelectObject(memory, bitmap.into());
        FillRect(memory, &RECT { left: 0, top: 0, right: w, bottom: h }, HBRUSH(GetStockObject(WHITE_BRUSH).0));
        for bit in 0..BITS as i32 {
            let color = if n >> bit & 1 == 1 { WHITE_BRUSH } else { BLACK_BRUSH };
            let r = RECT { left: bit * BLOCK, top: 0, right: (bit + 1) * BLOCK, bottom: BLOCK };
            FillRect(memory, &r, HBRUSH(GetStockObject(color).0));
        }
        for line in 0..(h - BLOCK) / 18 {
            let text: Vec<u16> =
                format!("{:05} fn exemplo_{line}(valor: u32) -> Result<(), Erro> {{ registrar(valor); }}", n as i32 + line)
                    .encode_utf16()
                    .collect();
            let _ = TextOutW(memory, 8, BLOCK + line * 18, &text);
        }
        let _ = BitBlt(dc, 0, 0, w, h, Some(memory), 0, 0, SRCCOPY);
        let _ = GdiFlush();
        SelectObject(memory, before);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(memory);
        ReleaseDC(Some(hwnd), dc);
    }
}

struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    manager: IMFDXGIDeviceManager,
}

impl Gpu {
    fn new() -> Result<Self> {
        // SAFETY: ponteiros de saída locais; objetos COM contados por referência.
        unsafe {
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let (device, context): (ID3D11Device, ID3D11DeviceContext) = (device.unwrap(), context.unwrap());
            let _ = context.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            let adapter = device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()?;
            println!("GPU: {}", String::from_utf16_lossy(&adapter.Description).trim_end_matches('\0'));
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.unwrap();
            manager.ResetDevice(&device, token)?;
            Ok(Self { video: device.cast()?, video_context: context.cast()?, device, context, manager })
        }
    }

    fn texture(&self, w: u32, h: u32, format: DXGI_FORMAT, bind: i32, staging: bool) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: if staging { D3D11_USAGE_STAGING } else { D3D11_USAGE_DEFAULT },
            BindFlags: bind as u32,
            CPUAccessFlags: if staging { D3D11_CPU_ACCESS_READ.0 as u32 } else { 0 },
            MiscFlags: 0,
        };
        let mut out = None;
        // SAFETY: descritor válido e ponteiro de saída local.
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut out))? };
        Ok(out.unwrap())
    }
}

/// Conversão de cor e cópia pela GPU (BGRA→NV12 antes de codificar, NV12→BGRA para exibir).
struct Converter {
    list: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

impl Converter {
    fn new(gpu: &Gpu, w: u32, h: u32) -> Result<Self> {
        let rate = DXGI_RATIONAL { Numerator: FPS, Denominator: 1 };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: w,
            InputHeight: h,
            OutputFrameRate: rate,
            OutputWidth: w,
            OutputHeight: h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        // SAFETY: descritor válido.
        unsafe {
            let list = gpu.video.CreateVideoProcessorEnumerator(&desc)?;
            let processor = gpu.video.CreateVideoProcessor(&list, 0)?;
            let area = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
            // O decodificador alinha a altura em 16: sem o recorte, as linhas de sobra entrariam na imagem.
            gpu.video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&area));
            Ok(Self { list, processor })
        }
    }

    fn blit(&self, gpu: &Gpu, from: &ID3D11Texture2D, slice: u32, to: &ID3D11Texture2D) -> Result<()> {
        // SAFETY: vistas criadas e soltas aqui; `ManuallyDrop` do fluxo é liberado depois do uso.
        unsafe {
            let input = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: slice },
                },
            };
            let mut input_view = None;
            gpu.video.CreateVideoProcessorInputView(from, &self.list, &input, Some(&mut input_view))?;
            let output = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut output_view = None;
            gpu.video.CreateVideoProcessorOutputView(to, &self.list, &output, Some(&mut output_view))?;
            let mut stream = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(input_view),
                ..Default::default()
            }];
            let result =
                gpu.video_context.VideoProcessorBlt(&self.processor, output_view.as_ref().unwrap(), 0, &stream);
            ManuallyDrop::drop(&mut stream[0].pInputSurface);
            result
        }
    }
}

fn media_type(subtype: &GUID, w: u32, h: u32) -> Result<IMFMediaType> {
    // SAFETY: tipo recém-criado, só atributos.
    unsafe {
        let kind = MFCreateMediaType()?;
        kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        kind.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        kind.SetUINT64(&MF_MT_FRAME_SIZE, (w as u64) << 32 | h as u64)?;
        kind.SetUINT64(&MF_MT_FRAME_RATE, (FPS as u64) << 32 | 1)?;
        kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1)?;
        kind.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        Ok(kind)
    }
}

/// `ProcessOutput`: `None` = precisa de mais entrada. `Err(MF_E_TRANSFORM_STREAM_CHANGE)` sobe para quem chama.
fn pull(mft: &IMFTransform, stream: u32) -> Result<Option<IMFSample>> {
    // SAFETY: amostra própria só quando o MFT não fornece; os `ManuallyDrop` são retirados exatamente uma vez.
    unsafe {
        let info = mft.GetOutputStreamInfo(stream)?;
        let provides = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0;
        let sample = if info.dwFlags & provides as u32 != 0 {
            None
        } else {
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(4 << 20))?)?;
            Some(sample)
        };
        let mut out = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: stream,
            pSample: ManuallyDrop::new(sample),
            ..Default::default()
        }];
        let mut status = 0;
        let result = mft.ProcessOutput(0, &mut out, &mut status);
        let sample = ManuallyDrop::take(&mut out[0].pSample);
        ManuallyDrop::drop(&mut out[0].pEvents);
        match result {
            Ok(()) => Ok(sample),
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(e) => Err(e),
        }
    }
}

fn tune(mft: &IMFTransform, settings: &[(GUID, VARIANT)]) {
    let Ok(codec) = mft.cast::<ICodecAPI>() else { return };
    for (key, value) in settings {
        // SAFETY: chave e valor vivos durante a chamada.
        // Cada MFT quer o liga/desliga num tipo diferente (VT_BOOL ou VT_UI4).
        let retry = |_| unsafe { codec.SetValue(key, &VARIANT::from(true)) };
        if let Err(e) = unsafe { codec.SetValue(key, value) }.or_else(retry) {
            println!("  ajuste recusado {key:?}: {}", e.code());
        }
    }
}

struct Encoder {
    mft: IMFTransform,
    events: Option<IMFMediaEventGenerator>,
    wanted: u32,
    ready: u32,
    /// Quadros entregues que ainda não viraram pacote.
    pending: u32,
    input: u32,
    output: u32,
}

impl Encoder {
    fn new(gpu: &Gpu, w: u32, h: u32, software: bool) -> Result<Self> {
        let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
        let kind = if software { MFT_ENUM_FLAG_SYNCMFT } else { MFT_ENUM_FLAG_HARDWARE };
        let mut last = windows::core::Error::from(E_FAIL);
        // SAFETY: a lista é copiada e a memória do sistema liberada em seguida.
        let found: Vec<IMFActivate> = unsafe {
            let (mut list, mut count) = (std::ptr::null_mut(), 0);
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                kind | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&output),
                &mut list,
                &mut count,
            )?;
            let found = (0..count as usize).filter_map(|i| (*list.add(i)).take()).collect();
            CoTaskMemFree(Some(list as _));
            found
        };
        for activate in found {
            let mut name = [0u16; 128];
            // SAFETY: buffer local.
            let _ = unsafe { activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut name, None) };
            let name = String::from_utf16_lossy(&name).trim_end_matches('\0').to_string();
            match Self::open(gpu, &activate, w, h) {
                Ok(encoder) => {
                    println!("codificador: {name} (assíncrono: {})", encoder.events.is_some());
                    return Ok(encoder);
                }
                Err(e) => {
                    println!("  {name} não serve nesta GPU: {}", e.code());
                    last = e;
                }
            }
        }
        Err(last)
    }

    fn open(gpu: &Gpu, activate: &IMFActivate, w: u32, h: u32) -> Result<Self> {
        // SAFETY: sequência documentada de configuração de um MFT.
        unsafe {
            let mft: IMFTransform = activate.ActivateObject()?;
            let attributes = mft.GetAttributes()?;
            let is_async = attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 1;
            if is_async {
                attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            }
            if attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 1 {
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager.as_raw() as usize)?;
            }
            let mode = std::env::var("MODO").unwrap_or_default();
            if mode.contains('a') {
                println!("  MF_LOW_LATENCY: {:?}", attributes.SetUINT32(&MF_LOW_LATENCY, 1).is_ok());
            }
            if mode.contains('b') {
                tune(&mft, &[(CODECAPI_AVEncCommonLowLatency, 1u32.into()), (CODECAPI_AVEncCommonRealTime, 1u32.into())]);
            }
            let control = if mode.contains('c') { eAVEncCommonRateControlMode_LowDelayVBR } else { eAVEncCommonRateControlMode_CBR };
            let bitrate = (w * h * 12).clamp(8_000_000, 60_000_000);
            tune(
                &mft,
                &[
                    (CODECAPI_AVLowLatencyMode, 1u32.into()),
                    (CODECAPI_AVEncCommonRateControlMode, (control.0 as u32).into()),
                    (CODECAPI_AVEncCommonMeanBitRate, bitrate.into()),
                    (CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into()),
                ],
            );
            let (mut inputs, mut outputs) = ([0u32], [0u32]);
            // E_NOTIMPL quer dizer ids fixos em zero.
            let _ = mft.GetStreamIDs(&mut inputs, &mut outputs);
            let (input, output) = (inputs[0], outputs[0]);
            let out = media_type(&MFVideoFormat_H264, w, h)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            mft.SetOutputType(output, &out, 0)?;
            mft.SetInputType(input, &media_type(&MFVideoFormat_NV12, w, h)?, 0)?;
            tune(&mft, &[(CODECAPI_AVEncMPVGOPSize, 100_000u32.into())]);
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let events = if is_async { Some(mft.cast()?) } else { None };
            Ok(Self { mft, events, wanted: 0, ready: 0, pending: 0, input, output })
        }
    }

    /// Lê os eventos já disponíveis de um codificador de hardware (assíncrono).
    fn drain_events(&mut self) -> Result<()> {
        let Some(events) = &self.events else { return Ok(()) };
        loop {
            // SAFETY: gerador vivo; sem espera.
            match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => match MF_EVENT_TYPE(unsafe { event.GetType()? } as i32) {
                    METransformNeedInput => self.wanted += 1,
                    METransformHaveOutput => self.ready += 1,
                    _ => {}
                },
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }

    fn until(&mut self, limit: Duration, done: impl Fn(&Self) -> bool) -> Result<bool> {
        let start = Instant::now();
        loop {
            self.drain_events()?;
            if done(self) {
                return Ok(true);
            }
            if start.elapsed() > limit {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_micros(100));
        }
    }

    fn encode(&mut self, sample: &IMFSample) -> Result<Vec<Vec<u8>>> {
        let hardware = self.events.is_some();
        if hardware && !self.until(Duration::from_millis(100), |e| e.wanted > 0)? {
            return Ok(Vec::new());
        }
        // SAFETY: amostra válida; bytes copiados antes de destravar.
        unsafe {
            self.mft.ProcessInput(self.input, sample, 0)?;
            let mut packets = Vec::new();
            if hardware {
                self.wanted -= 1;
            }
            self.pending += 1;
            // Espera o pacote DESTE quadro: parar no primeiro deixaria um quadro de atraso para sempre.
            let limit = Instant::now() + Duration::from_millis(100);
            while self.pending > 0 {
                if hardware && !self.until(limit.saturating_duration_since(Instant::now()), |e| e.ready > 0)? {
                    trace!("codificador reteve {} quadro(s)", self.pending);
                    break;
                }
                self.ready = self.ready.saturating_sub(1);
                let out = match pull(&self.mft, self.output) {
                    Ok(Some(out)) => out,
                    Ok(None) => break,
                    // O Quick Sync renegocia a saída antes do primeiro pacote e avisa de novo quando ele sai.
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        let kind = self.mft.GetOutputAvailableType(self.output, 0)?;
                        self.mft.SetOutputType(self.output, &kind, 0)?;
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                self.pending -= 1;
                let buffer = out.ConvertToContiguousBuffer()?;
                let (mut data, mut length) = (std::ptr::null_mut(), 0);
                buffer.Lock(&mut data, None, Some(&mut length))?;
                packets.push(std::slice::from_raw_parts(data, length as usize).to_vec());
                buffer.Unlock()?;
            }
            Ok(packets)
        }
    }
}

struct Decoder {
    mft: IMFTransform,
}

impl Decoder {
    fn new(gpu: &Gpu, w: u32, h: u32) -> Result<Self> {
        // SAFETY: decodificador H.264 do próprio Windows.
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager.as_raw() as usize)?;
            if std::env::var_os("SEM_LL").is_none() {
                tune(&mft, &[(CODECAPI_AVLowLatencyMode, 1u32.into())]);
            }
            mft.SetInputType(0, &media_type(&MFVideoFormat_H264, w, h)?, 0)?;
            let decoder = Self { mft };
            decoder.choose_output()?;
            decoder.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            decoder.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(decoder)
        }
    }

    fn choose_output(&self) -> Result<()> {
        // SAFETY: percorre os tipos oferecidos até o fim (erro MF_E_NO_MORE_TYPES).
        unsafe {
            for i in 0.. {
                let kind = self.mft.GetOutputAvailableType(0, i)?;
                if kind.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    return self.mft.SetOutputType(0, &kind, 0);
                }
            }
        }
        Ok(())
    }

    fn decode(&self, packet: &[u8], time: i64) -> Result<Vec<(ID3D11Texture2D, u32, IMFSample)>> {
        // SAFETY: buffer do tamanho exato do pacote; textura mantida viva pela amostra devolvida.
        unsafe {
            let buffer = MFCreateMemoryBuffer(packet.len() as u32)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(packet.as_ptr(), data, packet.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(packet.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            self.mft.ProcessInput(0, &sample, 0)?;
            let mut frames = Vec::new();
            loop {
                match pull(&self.mft, 0) {
                    Ok(Some(out)) => {
                        let surface: IMFDXGIBuffer = out.GetBufferByIndex(0)?.cast()?;
                        let mut texture: Option<ID3D11Texture2D> = None;
                        surface.GetResource(&ID3D11Texture2D::IID, &mut texture as *mut _ as _)?;
                        frames.push((texture.unwrap(), surface.GetSubresourceIndex()?, out));
                    }
                    Ok(None) => return Ok(frames),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        trace!("decodificador renegocia");
                        self.choose_output()?
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

/// Número do quadro lido dos blocos no plano Y já decodificado.
fn read_code(gpu: &Gpu, staging: &ID3D11Texture2D, texture: &ID3D11Texture2D, slice: u32) -> Result<u16> {
    let area = D3D11_BOX { left: 0, top: 0, front: 0, right: BITS * BLOCK as u32, bottom: BLOCK as u32, back: 1 };
    // SAFETY: a textura de leitura tem o tamanho da área copiada; o mapeamento é desfeito aqui.
    unsafe {
        gpu.context.CopySubresourceRegion(staging, 0, 0, 0, 0, texture, slice, Some(&area));
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        gpu.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
        let row = (map.pData as *const u8).add((BLOCK as u32 / 2 * map.RowPitch) as usize);
        let code = (0..BITS).fold(0u16, |code, bit| {
            let luma = *row.add((bit as i32 * BLOCK + BLOCK / 2) as usize);
            code | ((luma > 128) as u16) << bit
        });
        gpu.context.Unmap(staging, 0);
        Ok(code)
    }
}

fn percentile(values: &mut [f64], p: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    values.get(((values.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or(f64::NAN)
}

pub fn run(w: u32, h: u32, seconds: u32, software: bool) -> Result<()> {
    let (w, h) = (w & !1, h & !1);
    // SAFETY: inicialização do processo.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
    }
    let gpu = Gpu::new()?;
    let source = window(w!("MouseX origem"), 0, 0, w as i32, h as i32)?;
    let mirror = window(w!("MouseX espelho"), 60, 60, w as i32, h as i32)?;

    let painted: Painted = Arc::default();
    let stop = Arc::new(AtomicBool::new(false));
    let painter = {
        let (painted, stop, raw) = (painted.clone(), stop.clone(), source.0 as isize);
        std::thread::spawn(move || {
            let (mut n, mut next) = (1u16, Instant::now());
            while !stop.load(Ordering::Relaxed) {
                paint(HWND(raw as _), w as i32, h as i32, n);
                painted.lock().unwrap().insert(n, Instant::now());
                n = n.wrapping_add(1);
                next += Duration::from_micros(1_000_000 / FPS as u64);
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        })
    };

    // SAFETY: interoperação documentada entre D3D11 e WinRT; objetos vivos até o fim da função.
    let (device, item): (IDirect3DDevice, GraphicsCaptureItem) = unsafe {
        (
            CreateDirect3D11DeviceFromDXGIDevice(&gpu.device.cast::<IDXGIDevice>()?)?.cast()?,
            factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?.CreateForWindow(source)?,
        )
    };
    let size = item.Size()?;
    println!("janela {w}x{h}, captura {}x{}", size.Width, size.Height);
    let pool =
        Direct3D11CaptureFramePool::CreateFreeThreaded(&device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
    let (arrived, frames) = mpsc::channel();
    pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
        let _ = arrived.send(());
        Ok(())
    }))?;
    let session = pool.CreateCaptureSession(&item)?;
    session.SetIsCursorCaptureEnabled(false)?;
    println!("sem borda amarela: {}", session.SetIsBorderRequired(false).is_ok());

    // SAFETY: cadeia de troca para a janela do espelho, criada nesta thread.
    let swapchain = unsafe {
        let factory: IDXGIFactory2 = gpu.device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        factory.CreateSwapChainForHwnd(&gpu.device, mirror, &desc, None, None)?
    };
    let mut encoder = Encoder::new(&gpu, w, h, software)?;
    let decoder = Decoder::new(&gpu, w, h)?;
    let (to_nv12, to_bgra) = (Converter::new(&gpu, w, h)?, Converter::new(&gpu, w, h)?);
    let target = D3D11_BIND_RENDER_TARGET.0;
    let bgra = gpu.texture(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, target | D3D11_BIND_SHADER_RESOURCE.0, false)?;
    let staging = gpu.texture(BITS * BLOCK as u32, BLOCK as u32, DXGI_FORMAT_NV12, 0, true)?;
    session.StartCapture()?;

    let start = Instant::now();
    let (mut total, mut encoding, mut decoding) = (Vec::new(), Vec::new(), Vec::new());
    let mut arrival = Vec::new();
    let (mut captured, mut bytes, mut largest, mut wrong) = (0u32, 0usize, 0usize, 0u32);
    while start.elapsed() < Duration::from_secs(seconds as u64) {
        if frames.recv_timeout(Duration::from_millis(200)).is_err() {
            continue;
        }
        // Só o mais novo interessa: os anteriores na fila já são passado.
        let Some(frame) = std::iter::from_fn(|| pool.TryGetNextFrame().ok()).last() else { continue };
        captured += 1;
        let got = Instant::now();
        // SAFETY: chamadas D3D11/MF com objetos vivos; ver as funções acima.
        unsafe {
            let texture: ID3D11Texture2D = frame.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()?;
            gpu.context.CopyResource(&bgra, &texture);
            let nv12 = gpu.texture(w, h, DXGI_FORMAT_NV12, target, false)?;
            to_nv12.blit(&gpu, &bgra, 0, &nv12)?;
            let time = start.elapsed().as_micros() as i64 * 10;
            let sample = MFCreateSample()?;
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &nv12, 0, false)?;
            buffer.SetCurrentLength(w * h * 3 / 2)?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(10_000_000 / FPS as i64)?;
            let t = Instant::now();
            trace!("codificar {captured}");
            let packets = encoder.encode(&sample)?;
            trace!("pacotes {:?}", packets.iter().map(Vec::len).collect::<Vec<_>>());
            encoding.push(t.elapsed().as_secs_f64() * 1000.0);
            for packet in packets {
                bytes += packet.len();
                largest = largest.max(packet.len());
                let t = Instant::now();
                for (texture, slice, _keep) in decoder.decode(&packet, time)? {
                    let back: ID3D11Texture2D = swapchain.GetBuffer(0)?;
                    to_bgra.blit(&gpu, &texture, slice, &back)?;
                    swapchain.Present(0, DXGI_PRESENT(0)).ok()?;
                    let shown = Instant::now();
                    trace!("exibido");
                    decoding.push(t.elapsed().as_secs_f64() * 1000.0);
                    let code = read_code(&gpu, &staging, &texture, slice)?;
                    match painted.lock().unwrap().get(&code) {
                        Some(at) => {
                            total.push(shown.saturating_duration_since(*at).as_secs_f64() * 1000.0);
                            arrival.push(got.saturating_duration_since(*at).as_secs_f64() * 1000.0);
                        }
                        None => wrong += 1,
                    }
                }
            }
        }
        frame.Close()?;
    }
    println!("fim do laço");
    let elapsed = start.elapsed().as_secs_f64();
    stop.store(true, Ordering::Relaxed);
    let _ = painter.join();
    session.Close()?;
    pool.Close()?;
    let shown = total.len();
    // O começo inclui a subida do codificador; fora da conta.
    let mut steady = total.split_off(shown.min(30));
    println!("capturados {captured}, exibidos {shown} ({:.1} fps), código ilegível {wrong}", shown as f64 / elapsed);
    println!(
        "desenho -> exibido: mediana {:.1} ms, p95 {:.1} ms, máx {:.1} ms",
        percentile(&mut steady, 0.5),
        percentile(&mut steady, 0.95),
        percentile(&mut steady, 1.0)
    );
    println!("desenho -> captura: mediana {:.1} ms, p95 {:.1} ms", percentile(&mut arrival, 0.5), percentile(&mut arrival, 0.95));
    println!(
        "codificar p95 {:.1} ms, decodificar+exibir p95 {:.1} ms, {:.1} Mbit/s, maior quadro {} KB",
        percentile(&mut encoding, 0.95),
        percentile(&mut decoding, 0.95),
        bytes as f64 * 8.0 / elapsed / 1e6,
        largest / 1024
    );
    Ok(())
}
