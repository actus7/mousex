//! Vídeo pela GPU: captura (Windows.Graphics.Capture), H.264 (Media Foundation) e conversão de cor (D3D11).
use crate::geometry::Area;
use mousex_core::window::MAX_SIDE;
use std::{
    io,
    mem::ManuallyDrop,
    thread::sleep,
    time::{Duration, Instant},
};
use windows::{
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Win32::{
        Foundation::*,
        Graphics::{
            Direct2D::{Common::*, *},
            Direct3D::*,
            Direct3D11::*,
            Dxgi::Common::*,
            Dxgi::*,
        },
        Media::MediaFoundation::*,
        System::{
            Com::*,
            Variant::VARIANT,
            WinRT::{
                Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
                Graphics::Capture::IGraphicsCaptureItemInterop,
            },
        },
    },
    core::{Error, GUID, Interface, Result, factory},
};

const FPS: u32 = 60;
/// Quanto esperar o codificador ou o decodificador devolver o quadro que acabou de receber.
const PATIENCE: Duration = Duration::from_millis(250);
/// O H.264 de hardware recusa imagens menores.
const MIN_SIDE: u32 = 128;

/// Liga COM e Media Foundation na thread atual (uma vez por thread que usa vídeo).
pub fn start() -> Result<()> {
    // SAFETY: inicialização sem ponteiros; contada por thread/processo.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        MFStartup(MF_VERSION, MFSTARTUP_LITE)
    }
}

/// Tamanho do vídeo para uma janela: par (o 4:2:0 exige) e dentro do que o codificador aceita.
pub fn video_size(width: i32, height: i32) -> (u32, u32) {
    let side = |v: i32| (v.max(0) as u32).clamp(MIN_SIDE, MAX_SIDE) & !1;
    (side(width), side(height))
}

pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    video: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    manager: IMFDXGIDeviceManager,
}

impl Gpu {
    pub fn new() -> Result<Self> {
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
            let missing = || Error::from(E_POINTER);
            let device: ID3D11Device = device.ok_or_else(missing)?;
            let context: ID3D11DeviceContext = context.ok_or_else(missing)?;
            // O codificador usa o dispositivo nas threads dele.
            let _ = context.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or_else(missing)?;
            manager.ResetDevice(&device, token)?;
            Ok(Self { video: device.cast()?, video_context: context.cast()?, device, context, manager })
        }
    }

    pub fn texture(&self, width: u32, height: u32, format: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
        // A mistura dos popups (Direct2D) lê as texturas em cor; as de vídeo não aceitam essa ligação em toda placa.
        let read = if format == DXGI_FORMAT_B8G8R8A8_UNORM { D3D11_BIND_SHADER_RESOURCE.0 } else { 0 };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | read) as u32,
            ..Default::default()
        };
        let mut out = None;
        // SAFETY: descritor válido e ponteiro de saída local.
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut out))? };
        out.ok_or_else(|| E_POINTER.into())
    }

    pub fn copy(&self, from: &ID3D11Texture2D, crop: Area, to: &ID3D11Texture2D, at: (i32, i32)) {
        let area = D3D11_BOX {
            left: crop.x as u32,
            top: crop.y as u32,
            front: 0,
            right: crop.right() as u32,
            bottom: crop.bottom() as u32,
            back: 1,
        };
        // SAFETY: texturas vivas do mesmo dispositivo; o D3D11 ignora cópia fora dos limites.
        unsafe { self.context.CopySubresourceRegion(to, 0, at.0 as u32, at.1 as u32, 0, from, 0, Some(&area)) };
    }
}

/// Desenha popups sobre a imagem da janela respeitando a transparência: a sombra em volta de um menu do Chrome ou
/// do Electron é transparente, e copiada direto viraria uma moldura preta.
pub struct Blender(ID2D1DeviceContext);

impl Blender {
    pub fn new(gpu: &Gpu) -> Result<Self> {
        // SAFETY: dispositivo D2D sobre o mesmo D3D11, usado só pela thread que o criou.
        unsafe {
            let device = D2D1CreateDevice(&gpu.device.cast::<IDXGIDevice>()?, None)?;
            Ok(Self(device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?))
        }
    }

    fn bitmap(&self, texture: &ID3D11Texture2D, target: bool) -> Result<ID2D1Bitmap1> {
        let (alpha, options) = if target {
            (D2D1_ALPHA_MODE_IGNORE, D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW)
        } else {
            (D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_BITMAP_OPTIONS_NONE)
        };
        let properties = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: alpha },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: options,
            ..Default::default()
        };
        // SAFETY: superfície do mesmo dispositivo; propriedades vivas durante a chamada.
        unsafe { self.0.CreateBitmapFromDxgiSurface(&texture.cast::<IDXGISurface>()?, Some(&properties)) }
    }

    /// `layers`: (imagem, recorte dela, posição em `canvas`), de baixo para cima.
    pub fn draw(&self, canvas: &ID3D11Texture2D, layers: &[(ID3D11Texture2D, Area, (i32, i32))]) -> Result<()> {
        let rect = |x: i32, y: i32, width: i32, height: i32| D2D_RECT_F {
            left: x as f32,
            top: y as f32,
            right: (x + width) as f32,
            bottom: (y + height) as f32,
        };
        // SAFETY: bitmaps vivos até o EndDraw; o alvo é solto no fim para liberar a textura.
        unsafe {
            let target = self.bitmap(canvas, true)?;
            self.0.SetTarget(&target);
            self.0.BeginDraw();
            for (image, crop, at) in layers {
                let to = rect(at.0, at.1, crop.width, crop.height);
                let from = rect(crop.x, crop.y, crop.width, crop.height);
                let mode = D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR;
                self.0.DrawBitmap(&self.bitmap(image, false)?, Some(&to), 1.0, mode, Some(&from), None);
            }
            let result = self.0.EndDraw(None, None);
            self.0.SetTarget(None);
            result
        }
    }
}

/// Captura contínua de uma janela, coberta ou não. `notify` é chamada (de outra thread) a cada imagem nova.
pub struct Capture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    device: IDirect3DDevice,
    size: SizeInt32,
    /// Última imagem, em textura própria: a do sistema volta para a fila dele.
    pub image: Option<ID3D11Texture2D>,
}

impl Capture {
    pub fn new(gpu: &Gpu, window: HWND, notify: impl Fn() + Send + 'static) -> Result<Self> {
        // SAFETY: interoperação documentada entre D3D11 e WinRT.
        let (device, item): (IDirect3DDevice, GraphicsCaptureItem) = unsafe {
            (
                CreateDirect3D11DeviceFromDXGIDevice(&gpu.device.cast::<IDXGIDevice>()?)?.cast()?,
                factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?.CreateForWindow(window)?,
            )
        };
        let size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )?;
        pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
            notify();
            Ok(())
        }))?;
        let session = pool.CreateCaptureSession(&item)?;
        session.SetIsCursorCaptureEnabled(false)?;
        // Borda amarela: só o Windows 11 deixa tirar; no 10 ela fica.
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture()?;
        Ok(Self { pool, session, device, size, image: None })
    }

    /// Tamanho da imagem em `image`.
    pub fn size(&self) -> (i32, i32) {
        (self.size.Width, self.size.Height)
    }

    /// Copia a imagem mais nova, se houver. As anteriores na fila já são passado.
    pub fn update(&mut self, gpu: &Gpu) -> Result<bool> {
        let Some(frame) = std::iter::from_fn(|| self.pool.TryGetNextFrame().ok()).last() else { return Ok(false) };
        let now = frame.ContentSize()?;
        if now != self.size && now.Width > 0 && now.Height > 0 {
            // A janela mudou de tamanho: a imagem nesta fila ainda está cortada no tamanho antigo.
            frame.Close()?;
            self.pool.Recreate(&self.device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, now)?;
            (self.size, self.image) = (now, None);
            return Ok(false);
        }
        let image = match &self.image {
            Some(image) => image.clone(),
            None => gpu.texture(self.size.Width as u32, self.size.Height as u32, DXGI_FORMAT_B8G8R8A8_UNORM)?,
        };
        // SAFETY: a superfície do quadro é uma textura D3D11 do mesmo dispositivo.
        let texture: ID3D11Texture2D =
            unsafe { frame.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()? };
        gpu.copy(&texture, Area { x: 0, y: 0, width: self.size.Width, height: self.size.Height }, &image, (0, 0));
        self.image = Some(image);
        frame.Close()?;
        Ok(true)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// Conversão de cor e escala pela GPU.
pub struct Converter {
    list: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

/// `D3D11_VIDEO_PROCESSOR_COLOR_SPACE`: BT.709 com faixa 16–235, igual nos dois lados em qualquer placa.
const YUV_709: u32 = 1 << 2 | 1 << 4;
const RGB_FULL: u32 = 0;

impl Converter {
    /// `from`: tamanho útil da imagem de entrada; `to`: tamanho da superfície de saída; `area`: onde ela aparece.
    pub fn new(gpu: &Gpu, from: (u32, u32), to: (u32, u32), area: Area, encoding: bool) -> Result<Self> {
        let rate = DXGI_RATIONAL { Numerator: FPS, Denominator: 1 };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: from.0,
            InputHeight: from.1,
            OutputFrameRate: rate,
            OutputWidth: to.0,
            OutputHeight: to.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
        };
        let rect = |a: Area| RECT { left: a.x, top: a.y, right: a.right(), bottom: a.bottom() };
        let whole = Area { x: 0, y: 0, width: from.0 as i32, height: from.1 as i32 };
        let (source, target) = if encoding { (RGB_FULL, YUV_709) } else { (YUV_709, RGB_FULL) };
        // SAFETY: descritores e retângulos locais, copiados pelo driver.
        unsafe {
            let list = gpu.video.CreateVideoProcessorEnumerator(&desc)?;
            let processor = gpu.video.CreateVideoProcessor(&list, 0)?;
            let context = &gpu.video_context;
            // O decodificador alinha a altura em 16: sem o recorte, as linhas de sobra entrariam na imagem.
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&rect(whole)));
            context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&rect(area)));
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let color = |bits: u32| D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: bits };
            context.VideoProcessorSetStreamColorSpace(&processor, 0, &color(source));
            context.VideoProcessorSetOutputColorSpace(&processor, &color(target));
            Ok(Self { list, processor })
        }
    }

    pub fn run(&self, gpu: &Gpu, from: &ID3D11Texture2D, slice: u32, to: &ID3D11Texture2D) -> Result<()> {
        // SAFETY: vistas criadas e soltas aqui; o `ManuallyDrop` do fluxo é liberado depois do uso.
        unsafe {
            let input = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: slice },
                },
            };
            let (mut input_view, mut output_view) = (None, None);
            gpu.video.CreateVideoProcessorInputView(from, &self.list, &input, Some(&mut input_view))?;
            let output = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            gpu.video.CreateVideoProcessorOutputView(to, &self.list, &output, Some(&mut output_view))?;
            let mut stream = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(input_view),
                ..Default::default()
            }];
            let result = gpu.video_context.VideoProcessorBlt(&self.processor, output_view.as_ref(), 0, &stream);
            ManuallyDrop::drop(&mut stream[0].pInputSurface);
            result
        }
    }
}

fn media_type(subtype: &GUID, (width, height): (u32, u32)) -> Result<IMFMediaType> {
    // SAFETY: tipo recém-criado, só atributos.
    unsafe {
        let kind = MFCreateMediaType()?;
        kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        kind.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        kind.SetUINT64(&MF_MT_FRAME_SIZE, (width as u64) << 32 | height as u64)?;
        kind.SetUINT64(&MF_MT_FRAME_RATE, (FPS as u64) << 32 | 1)?;
        kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1)?;
        kind.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        Ok(kind)
    }
}

enum Output {
    Sample(IMFSample),
    NeedInput,
    /// O MFT quer renegociar o formato de saída antes de continuar.
    Renegotiate,
}

fn pull(mft: &IMFTransform, stream: u32) -> Result<Output> {
    // SAFETY: amostra própria só quando o MFT não fornece; cada `ManuallyDrop` é retirado exatamente uma vez.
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
        let buffer =
            MFT_OUTPUT_DATA_BUFFER { dwStreamID: stream, pSample: ManuallyDrop::new(sample), ..Default::default() };
        let (mut out, mut status) = ([buffer], 0);
        let result = mft.ProcessOutput(0, &mut out, &mut status);
        let sample = ManuallyDrop::take(&mut out[0].pSample);
        ManuallyDrop::drop(&mut out[0].pEvents);
        match (result, sample) {
            (Ok(()), Some(sample)) => Ok(Output::Sample(sample)),
            (Ok(()), None) => Ok(Output::NeedInput),
            (Err(e), _) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(Output::NeedInput),
            (Err(e), _) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => Ok(Output::Renegotiate),
            (Err(e), _) => Err(e),
        }
    }
}

fn set(mft: &IMFTransform, key: GUID, value: u32) -> Result<()> {
    let codec: ICodecAPI = mft.cast()?;
    // Cada MFT quer o liga/desliga num tipo (VT_UI4 ou VT_BOOL).
    // SAFETY: chave e valor vivos durante a chamada.
    unsafe {
        codec
            .SetValue(&key, &VARIANT::from(value))
            .or_else(|error| if value <= 1 { codec.SetValue(&key, &VARIANT::from(value == 1)) } else { Err(error) })
    }
}

pub struct Encoder {
    mft: IMFTransform,
    /// Só nos de hardware, que avisam por eventos quando querem entrada e quando têm saída.
    events: Option<IMFMediaEventGenerator>,
    wanted: u32,
    ready: u32,
    input: u32,
    output: u32,
    size: (u32, u32),
    converter: Converter,
    clock: Instant,
}

impl Encoder {
    /// Primeiro codificador que aceita esta GPU: hardware, depois o da Microsoft por software.
    pub fn new(gpu: &Gpu, size: (u32, u32), software: bool) -> Result<Self> {
        let mut last = Error::from(MF_E_TOPO_CODEC_NOT_FOUND);
        let kinds =
            if software { &[MFT_ENUM_FLAG_SYNCMFT][..] } else { &[MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SYNCMFT] };
        for &kind in kinds {
            for activate in Self::list(kind)? {
                match Self::open(gpu, &activate, size) {
                    Ok(encoder) => return Ok(encoder),
                    Err(error) => last = error,
                }
            }
        }
        Err(last)
    }

    fn list(kind: MFT_ENUM_FLAG) -> Result<Vec<IMFActivate>> {
        let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
        let (mut list, mut count) = (std::ptr::null_mut(), 0);
        // SAFETY: a lista do sistema é esvaziada e liberada aqui.
        unsafe {
            let flags = kind | MFT_ENUM_FLAG_SORTANDFILTER;
            MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, None, Some(&output), &mut list, &mut count)?;
            let found = (0..count as usize).filter_map(|i| (*list.add(i)).take()).collect();
            CoTaskMemFree(Some(list as _));
            Ok(found)
        }
    }

    fn open(gpu: &Gpu, activate: &IMFActivate, size: (u32, u32)) -> Result<Self> {
        // SAFETY: sequência documentada de configuração de um MFT.
        unsafe {
            let mft: IMFTransform = activate.ActivateObject()?;
            let attributes = mft.GetAttributes()?;
            let events = if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 1 {
                attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                Some(mft.cast()?)
            } else {
                None
            };
            // Sem isto o Quick Sync segura um quadro: atraso fixo, e a última imagem nunca sairia.
            attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;
            if attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 1 {
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager.as_raw() as usize)?;
            }
            let bitrate = (size.0 * size.1 * 12).clamp(8_000_000, 60_000_000);
            // Preferências: um codificador que recuse alguma ainda serve.
            let _ = set(&mft, CODECAPI_AVLowLatencyMode, 1);
            let _ = set(&mft, CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR.0 as u32);
            let _ = set(&mft, CODECAPI_AVEncCommonMeanBitRate, bitrate);
            let _ = set(&mft, CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            let (mut inputs, mut outputs) = ([0u32], [0u32]);
            // E_NOTIMPL quer dizer ids fixos em zero.
            let _ = mft.GetStreamIDs(&mut inputs, &mut outputs);
            let (input, output) = (inputs[0], outputs[0]);
            let out = media_type(&MFVideoFormat_H264, size)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            mft.SetOutputType(output, &out, 0)?;
            mft.SetInputType(input, &media_type(&MFVideoFormat_NV12, size)?, 0)?;
            // Rede local sem perda: um quadro-chave no começo basta.
            let _ = set(&mft, CODECAPI_AVEncMPVGOPSize, 100_000);
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let whole = Area { x: 0, y: 0, width: size.0 as i32, height: size.1 as i32 };
            let converter = Converter::new(gpu, size, size, whole, true)?;
            Ok(Self { mft, events, wanted: 0, ready: 0, input, output, size, converter, clock: Instant::now() })
        }
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Espera um evento do codificador de hardware; `false` se não veio a tempo.
    fn until(&mut self, limit: Instant, done: impl Fn(&Self) -> bool) -> Result<bool> {
        let Some(events) = self.events.clone() else { return Ok(true) };
        loop {
            // SAFETY: gerador vivo; leitura sem espera.
            match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT).and_then(|event| event.GetType()) } {
                Ok(kind) if kind == METransformNeedInput.0 as u32 => self.wanted += 1,
                Ok(kind) if kind == METransformHaveOutput.0 as u32 => self.ready += 1,
                Ok(_) => {}
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    if done(self) {
                        return Ok(true);
                    }
                    if Instant::now() > limit {
                        return Ok(false);
                    }
                    sleep(Duration::from_micros(200));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Codifica uma imagem BGRA do tamanho do codificador. Vazio: o codificador não devolveu o quadro.
    pub fn encode(&mut self, gpu: &Gpu, image: &ID3D11Texture2D) -> Result<Vec<u8>> {
        let limit = Instant::now() + PATIENCE;
        if !self.until(limit, |e| e.wanted > 0)? {
            return Ok(Vec::new());
        }
        let hardware = self.events.is_some();
        // SAFETY: textura e amostra vivas durante o uso; bytes copiados antes de destravar o buffer.
        unsafe {
            // Textura nova a cada quadro: a anterior ainda pode estar em uso pelo codificador.
            let nv12 = gpu.texture(self.size.0, self.size.1, DXGI_FORMAT_NV12)?;
            self.converter.run(gpu, image, 0, &nv12)?;
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &nv12, 0, false)?;
            buffer.SetCurrentLength(self.size.0 * self.size.1 * 3 / 2)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.clock.elapsed().as_micros() as i64 * 10)?;
            sample.SetSampleDuration(10_000_000 / FPS as i64)?;
            self.mft.ProcessInput(self.input, &sample, 0)?;
            self.wanted = self.wanted.saturating_sub(1);
            loop {
                if hardware {
                    if !self.until(limit, |e| e.ready > 0)? {
                        return Ok(Vec::new());
                    }
                    self.ready -= 1;
                }
                match pull(&self.mft, self.output)? {
                    Output::Sample(out) => {
                        let buffer = out.ConvertToContiguousBuffer()?;
                        let (mut data, mut length) = (std::ptr::null_mut(), 0);
                        buffer.Lock(&mut data, None, Some(&mut length))?;
                        let bytes = std::slice::from_raw_parts(data, length as usize).to_vec();
                        buffer.Unlock()?;
                        return Ok(bytes);
                    }
                    Output::Renegotiate => {
                        let kind = self.mft.GetOutputAvailableType(self.output, 0)?;
                        self.mft.SetOutputType(self.output, &kind, 0)?;
                    }
                    Output::NeedInput if hardware => {}
                    Output::NeedInput => return Ok(Vec::new()),
                }
            }
        }
    }
}

/// Imagem decodificada; a amostra mantém a textura do decodificador reservada.
pub struct Picture {
    pub texture: ID3D11Texture2D,
    pub slice: u32,
    _sample: IMFSample,
}

pub struct Decoder {
    mft: IMFTransform,
    size: (u32, u32),
    clock: Instant,
}

impl Decoder {
    pub fn new(gpu: &Gpu, size: (u32, u32)) -> Result<Self> {
        // SAFETY: decodificador H.264 do próprio Windows, sequência documentada.
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager.as_raw() as usize)?;
            // Obrigatório: sem baixa latência ele junta quadros até travar.
            set(&mft, CODECAPI_AVLowLatencyMode, 1)?;
            mft.SetInputType(0, &media_type(&MFVideoFormat_H264, size)?, 0)?;
            let decoder = Self { mft, size, clock: Instant::now() };
            decoder.choose_output()?;
            decoder.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            decoder.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(decoder)
        }
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    fn choose_output(&self) -> Result<()> {
        for index in 0.. {
            // SAFETY: percorre os tipos oferecidos; o fim da lista vem como erro.
            unsafe {
                let kind = self.mft.GetOutputAvailableType(0, index)?;
                if kind.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    return self.mft.SetOutputType(0, &kind, 0);
                }
            }
        }
        Ok(())
    }

    /// Decodifica um quadro e devolve a imagem mais nova pronta.
    pub fn decode(&self, packet: &[u8]) -> Result<Option<Picture>> {
        // SAFETY: buffer do tamanho exato do pacote; a textura vive enquanto a amostra viver.
        unsafe {
            let buffer = MFCreateMemoryBuffer(packet.len() as u32)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(packet.as_ptr(), data, packet.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(packet.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.clock.elapsed().as_micros() as i64 * 10)?;
            self.mft.ProcessInput(0, &sample, 0)?;
            let mut newest = None;
            let limit = Instant::now() + PATIENCE;
            while Instant::now() < limit {
                match pull(&self.mft, 0)? {
                    Output::Sample(out) => {
                        let surface: IMFDXGIBuffer = out.GetBufferByIndex(0)?.cast()?;
                        let mut texture: Option<ID3D11Texture2D> = None;
                        surface.GetResource(&ID3D11Texture2D::IID, &mut texture as *mut _ as _)?;
                        let texture = texture.ok_or_else(|| Error::from(E_POINTER))?;
                        newest = Some(Picture { texture, slice: surface.GetSubresourceIndex()?, _sample: out });
                    }
                    Output::Renegotiate => self.choose_output()?,
                    Output::NeedInput => break,
                }
            }
            Ok(newest)
        }
    }
}

/// Contexto no erro de vídeo, para o log dizer em que parte falhou.
pub fn failed(what: &'static str) -> impl Fn(Error) -> io::Error {
    move |error| io::Error::other(format!("{what}: {error}"))
}
