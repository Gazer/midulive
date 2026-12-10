//! `PixelBuffer` en Linux: memoria CPU con conteo de referencias, compatible en
//! su uso con el `CVPixelBuffer` de macOS (BGRA de 32 bits y NV12).
//!
//! Lectura: `lock_read` da cada plano como `&[u8]` mientras dura el bloqueo.
//! Escritura: sólo sobre un `PixelBufferMut`, un buffer recién creado del que no
//! existe ninguna otra referencia. Al terminar se convierte en un `PixelBuffer`
//! para publicarlo. Los buffers de vídeo no se comparten con la GPU: el
//! compositor y el codificador de Linux trabajan en CPU/FFmpeg.

#![allow(non_upper_case_globals)]

use std::sync::{Arc, RwLock, RwLockReadGuard};

/// `kCVPixelFormatType_32BGRA` (mismo valor que en CoreVideo).
pub const kCVPixelFormatType_32BGRA: u32 = 0x4247_5241;
/// `kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange`.
pub const kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange: u32 = 0x3432_3076;
/// `kCVPixelFormatType_420YpCbCr8BiPlanarFullRange`.
pub const kCVPixelFormatType_420YpCbCr8BiPlanarFullRange: u32 = 0x3432_3066;
/// `kCVPixelFormatType_OneComponent8`.
pub const kCVPixelFormatType_OneComponent8: u32 = 0x4C30_3038;
/// `kCVPixelFormatType_32RGBA` (no existe en CoreVideo, pero lo usa la captura).
pub const kCVPixelFormatType_32RGBA: u32 = 0x5247_4241;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
}

struct Buffer {
    width: usize,
    height: usize,
    pixel_format: u32,
    matrix: ColorMatrix,
    video_range: bool,
    bt601: bool,
    p3: bool,
    /// Y en NV12 (stride = width) o BGRA (stride = width * 4).
    data: RwLock<Vec<u8>>,
    /// Plano UV de NV12 (intercalado U/V).
    chroma: RwLock<Vec<u8>>,
}

/// Buffer de imagen compartible entre hilos.
#[derive(Clone)]
pub struct PixelBuffer(Arc<Buffer>);

impl std::fmt::Debug for PixelBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PixelBuffer")
            .field("width", &self.width())
            .field("height", &self.height())
            .field("format", &format_args!("{:#x}", self.pixel_format()))
            .finish()
    }
}

impl PartialEq for PixelBuffer {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PixelBuffer {}

// SAFETY: el contenido va tras `RwLock`; compartir el `Arc` entre hilos no da
// acceso mutable sin el bloqueo de escritura (que exige `&mut PixelBufferMut`).
unsafe impl Send for PixelBuffer {}
unsafe impl Sync for PixelBuffer {}

impl PixelBuffer {
    pub fn width(&self) -> usize {
        self.0.width
    }

    pub fn height(&self) -> usize {
        self.0.height
    }

    pub fn pixel_format(&self) -> u32 {
        self.0.pixel_format
    }

    pub fn is_planar(&self) -> bool {
        matches!(
            self.0.pixel_format,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange | kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        )
    }

    pub fn is_bt601(&self) -> bool {
        self.0.bt601
    }

    pub fn is_p3(&self) -> bool {
        self.0.p3
    }

    pub fn is_video_range(&self) -> bool {
        self.0.video_range
    }

    pub fn matrix(&self) -> ColorMatrix {
        self.0.matrix
    }

    /// Crea un buffer BGRA a partir de sus píxeles (premultiplicados).
    pub fn from_bgra(width: usize, height: usize, data: Vec<u8>, bt601: bool) -> Option<Self> {
        if width == 0 || height == 0 || data.len() < width * height * 4 {
            return None;
        }
        Some(Self(Arc::new(Buffer {
            width,
            height,
            pixel_format: kCVPixelFormatType_32BGRA,
            matrix: if bt601 { ColorMatrix::Bt601 } else { ColorMatrix::Bt709 },
            video_range: false,
            bt601,
            p3: false,
            data: RwLock::new(data),
            chroma: RwLock::new(Vec::new()),
        })))
    }

    /// Crea un buffer RGBA (la captura de XCap entrega RGBA).
    pub fn from_rgba(width: usize, height: usize, mut data: Vec<u8>) -> Option<Self> {
        for px in data.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        Self::from_bgra(width, height, data, false)
    }

    /// Crea un buffer NV12 a partir de sus dos planos (tightly packed).
    pub fn from_nv12(
        width: usize,
        height: usize,
        luma: Vec<u8>,
        chroma: Vec<u8>,
        video_range: bool,
        bt601: bool,
    ) -> Option<Self> {
        let (w, h) = (width & !1, height & !1);
        if w == 0 || h == 0 || luma.len() < w * h || chroma.len() < w * h / 2 {
            return None;
        }
        Some(Self(Arc::new(Buffer {
            width: w,
            height: h,
            pixel_format: if video_range {
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            } else {
                kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
            },
            matrix: if bt601 { ColorMatrix::Bt601 } else { ColorMatrix::Bt709 },
            video_range,
            bt601,
            p3: false,
            data: RwLock::new(luma),
            chroma: RwLock::new(chroma),
        })))
    }

    /// Bloquea la memoria para leerla. Se desbloquea al soltar el guardián.
    pub fn lock_read(&self) -> Option<ReadLock<'_>> {
        let data = self.0.data.read().ok()?;
        let chroma = if self.is_planar() { Some(self.0.chroma.read().ok()?) } else { None };
        Some(ReadLock { buf: &self.0, data, chroma })
    }

    /// Copia el plano 0 (luma o BGRA) a un `Vec`, útil para entregar a FFmpeg.
    pub fn copy_plane0(&self) -> Vec<u8> {
        self.0.data.read().map(|d| d.clone()).unwrap_or_default()
    }

    /// Copia el plano UV de NV12.
    pub fn copy_chroma(&self) -> Vec<u8> {
        self.0.chroma.read().map(|d| d.clone()).unwrap_or_default()
    }
}

/// Plano de un buffer bloqueado: `data` cubre `stride * height` bytes.
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

impl Plane<'_> {
    pub fn row(&self, y: usize, len: usize) -> &[u8] {
        let start = y.saturating_mul(self.stride).min(self.data.len());
        let end = start.saturating_add(len.min(self.stride)).min(self.data.len());
        &self.data[start..end]
    }
}

/// Plano de un buffer bloqueado para escribir: `data` cubre `stride * height` bytes.
pub struct PlaneMut<'a> {
    pub data: &'a mut [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

/// Memoria de un buffer bloqueada para lectura.
pub struct ReadLock<'a> {
    buf: &'a Buffer,
    data: RwLockReadGuard<'a, Vec<u8>>,
    chroma: Option<RwLockReadGuard<'a, Vec<u8>>>,
}

impl ReadLock<'_> {
    /// El plano `index` (0 en buffers no planares; 1 es el UV en NV12).
    pub fn plane(&self, index: usize) -> Option<Plane<'_>> {
        match (self.buf.pixel_format, index) {
            (kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange | kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, 0) => {
                Some(Plane { data: &self.data, stride: self.buf.width, width: self.buf.width, height: self.buf.height })
            }
            (kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange | kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, 1) => {
                let chroma = self.chroma.as_ref()?;
                Some(Plane {
                    data: &chroma,
                    stride: self.buf.width,
                    width: self.buf.width / 2,
                    height: self.buf.height / 2,
                })
            }
            (_, 0) => {
                let bytes = bpp(self.buf.pixel_format)?;
                Some(Plane {
                    data: &self.data,
                    stride: self.buf.width * bytes,
                    width: self.buf.width,
                    height: self.buf.height,
                })
            }
            _ => None,
        }
    }
}

/// Buffer recién creado del que no existe ninguna otra referencia: el único
/// que se puede escribir desde la CPU.
pub struct PixelBufferMut(Buffer);

// SAFETY: no se clona ni se comparte mientras existe; puede moverse a otro hilo
// para prepararlo antes de publicarlo.
unsafe impl Send for PixelBufferMut {}

impl PixelBufferMut {
    pub fn width(&self) -> usize {
        self.0.width
    }

    pub fn height(&self) -> usize {
        self.0.height
    }

    pub fn lock(&mut self) -> Option<WriteLock<'_>> {
        let (width, height, pixel_format) = (self.0.width, self.0.height, self.0.pixel_format);
        let data = self.0.data.get_mut().ok()?;
        let planar = matches!(
            pixel_format,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange | kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        );
        let chroma = planar.then(|| self.0.chroma.get_mut().ok()).flatten();
        Some(WriteLock { width, height, pixel_format, data, chroma })
    }

    /// El buffer, ya escrito, para publicarlo.
    pub fn into_shared(self) -> PixelBuffer {
        PixelBuffer(Arc::new(self.0))
    }
}

/// Memoria de un `PixelBufferMut` bloqueada para escritura.
pub struct WriteLock<'a> {
    width: usize,
    height: usize,
    pixel_format: u32,
    data: &'a mut Vec<u8>,
    chroma: Option<&'a mut Vec<u8>>,
}

impl WriteLock<'_> {
    pub fn plane_mut(&mut self, index: usize) -> Option<PlaneMut<'_>> {
        match (self.pixel_format, index) {
            (kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange | kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, 0) => {
                Some(PlaneMut { data: self.data, stride: self.width, width: self.width, height: self.height })
            }
            (kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange | kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, 1) => {
                let chroma = self.chroma.as_mut()?;
                Some(PlaneMut { data: chroma, stride: self.width, width: self.width / 2, height: self.height / 2 })
            }
            (_, 0) => {
                let bytes = bpp(self.pixel_format)?;
                Some(PlaneMut {
                    data: self.data,
                    stride: self.width * bytes,
                    width: self.width,
                    height: self.height,
                })
            }
            _ => None,
        }
    }
}

fn bpp(format: u32) -> Option<usize> {
    match format {
        kCVPixelFormatType_32BGRA | kCVPixelFormatType_32RGBA => Some(4),
        kCVPixelFormatType_OneComponent8 => Some(1),
        _ => None,
    }
}

/// Pool de buffers de un tamaño y formato. En Linux no hay pool del sistema:
/// se reserva memoria nueva y se libera al soltarla.
pub struct BufferPool {
    pub width: u32,
    pub height: u32,
    pixel_format: u32,
    matrix: ColorMatrix,
}

impl BufferPool {
    pub fn new(width: u32, height: u32, pixel_format: u32, matrix: ColorMatrix) -> Option<Self> {
        if !(1..=16384).contains(&width) || !(1..=16384).contains(&height) {
            return None;
        }
        Some(Self { width, height, pixel_format, matrix })
    }

    pub fn release_unused(&self) {}

    pub fn next(&self) -> Option<PixelBuffer> {
        self.next_mut().map(PixelBufferMut::into_shared)
    }

    pub fn next_mut(&self) -> Option<PixelBufferMut> {
        let (w, h) = (self.width as usize, self.height as usize);
        let (data, chroma) = if matches!(
            self.pixel_format,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange | kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        ) {
            (vec![16u8; w * h], vec![128u8; w * h / 2])
        } else {
            (vec![0u8; w * h * bpp(self.pixel_format)?], Vec::new())
        };
        Some(PixelBufferMut(Buffer {
            width: w,
            height: h,
            pixel_format: self.pixel_format,
            matrix: self.matrix,
            video_range: matches!(
                self.pixel_format,
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            ),
            bt601: self.matrix == ColorMatrix::Bt601,
            p3: false,
            data: RwLock::new(data),
            chroma: RwLock::new(chroma),
        }))
    }
}
