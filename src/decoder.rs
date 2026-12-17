//! Decoders for different TIFF compression methods.

use std::collections::HashMap;
use std::fmt::Debug;
use std::io::{Cursor, Read};

use bytes::Bytes;
use flate2::bufread::ZlibDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::error::{AsyncTiffError, AsyncTiffResult, TiffError, TiffFormatError};
use crate::tags::{Compression, PhotometricInterpretation, Tag};

/// A registry of decoders.
///
/// This allows end users to register their own decoders, for custom compression methods, or
/// override the default decoder implementations.
///
/// ```
/// use async_tiff::decoder::DecoderRegistry;
///
/// // Default registry includes Deflate, LZW, JPEG, ZSTD.
/// let registry = DecoderRegistry::default();
///
/// // Empty registry for manual configuration.
/// let empty = DecoderRegistry::empty();
/// ```
#[derive(Debug)]
pub struct DecoderRegistry(HashMap<Compression, Box<dyn Decoder>>);

impl DecoderRegistry {
    /// Create a new decoder registry with no decoders registered
    pub fn empty() -> Self {
        Self(HashMap::new())
    }
}

impl AsRef<HashMap<Compression, Box<dyn Decoder>>> for DecoderRegistry {
    fn as_ref(&self) -> &HashMap<Compression, Box<dyn Decoder>> {
        &self.0
    }
}

impl AsMut<HashMap<Compression, Box<dyn Decoder>>> for DecoderRegistry {
    fn as_mut(&mut self) -> &mut HashMap<Compression, Box<dyn Decoder>> {
        &mut self.0
    }
}

impl Default for DecoderRegistry {
    fn default() -> Self {
        let mut registry = HashMap::with_capacity(6);
        registry.insert(Compression::None, Box::new(UncompressedDecoder) as _);
        registry.insert(Compression::Deflate, Box::new(DeflateDecoder) as _);
        registry.insert(Compression::OldDeflate, Box::new(DeflateDecoder) as _);
        #[cfg(feature = "lerc")]
        registry.insert(Compression::LERC, Box::new(LercDecoder) as _);
        #[cfg(feature = "lzma")]
        registry.insert(Compression::LZMA, Box::new(LZMADecoder) as _);
        registry.insert(Compression::LZW, Box::new(LZWDecoder) as _);
        registry.insert(Compression::ModernJPEG, Box::new(JPEGDecoder) as _);
        #[cfg(feature = "jpeg2k")]
        registry.insert(Compression::JPEG2k, Box::new(JPEG2kDecoder) as _);
        #[cfg(feature = "webp")]
        registry.insert(Compression::WebP, Box::new(WebPDecoder) as _);
        registry.insert(Compression::ZSTD, Box::new(ZstdDecoder) as _);
        Self(registry)
    }
}

/// A trait to decode a TIFF tile.
pub trait Decoder: Debug + Send + Sync {
    /// Decode a TIFF tile.
    fn decode_tile(
        &self,
        buffer: Bytes,
        photometric_interpretation: PhotometricInterpretation,
        jpeg_tables: Option<&[u8]>,
        samples_per_pixel: u16,
        bits_per_sample: u16,
        lerc_parameters: Option<&[u32]>,
    ) -> AsyncTiffResult<Vec<u8>>;
}

/// A decoder for the Deflate compression method.
#[derive(Debug, Clone)]
pub struct DeflateDecoder;

impl Decoder for DeflateDecoder {
    fn decode_tile(
        &self,
        buffer: Bytes,
        _photometric_interpretation: PhotometricInterpretation,
        _jpeg_tables: Option<&[u8]>,
        _samples_per_pixel: u16,
        _bits_per_sample: u16,
        _lerc_parameters: Option<&[u32]>,
    ) -> AsyncTiffResult<Vec<u8>> {
        let mut decoder = ZlibDecoder::new(Cursor::new(buffer));
        let mut buf = Vec::new();
        decoder.read_to_end(&mut buf)?;
        Ok(buf)
    }
}

/// A decoder for the JPEG compression method.
#[derive(Debug, Clone)]
pub struct JPEGDecoder;

impl Decoder for JPEGDecoder {
    fn decode_tile(
        &self,
        buffer: Bytes,
        photometric_interpretation: PhotometricInterpretation,
        jpeg_tables: Option<&[u8]>,
        _samples_per_pixel: u16,
        _bits_per_sample: u16,
        _lerc_parameters: Option<&[u32]>,
    ) -> AsyncTiffResult<Vec<u8>> {
        decode_modern_jpeg(buffer, photometric_interpretation, jpeg_tables)
    }
}

/// A decoder for the LERC compression method.
#[cfg(feature = "lerc")]
#[derive(Debug, Clone)]
pub struct LercDecoder;

/// Helper to decode and convert to bytes
///
/// The LERC mask is applied as libtiff does: invalid pixels become `invalid_value` (NaN for
/// floats), a blob with one band per sample is interleaved into pixel order, and an 8-bit blob
/// with one value fewer than `samples_per_pixel` gets its alpha band from the mask.
#[cfg(feature = "lerc")]
fn decode_lerc<T: lerc::LercDataType + bytemuck::Pod>(
    buffer: &[u8],
    info: &lerc::BlobInfo,
    samples_per_pixel: usize,
    invalid_value: Option<T>,
) -> AsyncTiffResult<Vec<u8>> {
    let pixels = info.width as usize * info.height as usize;
    let depth = info.depth as usize;
    let bands = info.bands as usize;
    let masks = info.masks as usize;

    let (data, mask) = lerc::decode::<T>(
        buffer,
        info.width as usize,
        info.height as usize,
        depth,
        bands,
        masks,
    )
    .map_err(|e| AsyncTiffError::General(format!("LERC decode failed: {e}")))?;

    // Without a mask every pixel is valid
    let mask = mask.filter(|_| masks > 0);
    if masks > 1 && masks != bands {
        return Err(AsyncTiffError::General(format!(
            "Unexpected LERC mask count {masks} for {bands} bands"
        )));
    }
    let is_valid = |band: usize, pixel: usize| {
        mask.as_ref()
            .is_none_or(|mask| mask[(band % masks) * pixels + pixel] != 0)
    };

    // An 8-bit image whose alpha band was stored as the LERC mask; a tile with no transparent
    // pixels has no mask, so it is fully opaque
    if bands == 1 && masks <= 1 && samples_per_pixel == depth + 1 && T::LERC_TYPE == 1 {
        let data: &[u8] = bytemuck::cast_slice(&data);
        let mut out = Vec::with_capacity(pixels * samples_per_pixel);
        for (pixel, values) in data.chunks_exact(depth).enumerate() {
            out.extend_from_slice(values);
            out.push(if is_valid(0, pixel) { 255 } else { 0 });
        }
        return Ok(out);
    }

    // With one band and nothing to mask, the data is already in pixel order
    if bands == 1 && (mask.is_none() || invalid_value.is_none()) {
        return Ok(bytemuck::cast_slice(&data).to_vec());
    }

    // LERC stores bands one after another; TIFF wants the samples of a pixel together
    let mut out = Vec::with_capacity(data.len());
    for pixel in 0..pixels {
        for band in 0..bands {
            let start = (band * pixels + pixel) * depth;
            let values = &data[start..start + depth];
            match invalid_value {
                Some(invalid) if !is_valid(band, pixel) => {
                    out.extend(std::iter::repeat_n(invalid, depth))
                }
                _ => out.extend_from_slice(values),
            }
        }
    }

    // TODO: in the future we could avoid this copy by allowing the return type of the decoder to
    // be a typed array, not just Vec<u8>
    Ok(bytemuck::cast_slice(&out).to_vec())
}

#[cfg(feature = "lerc")]
impl Decoder for LercDecoder {
    fn decode_tile(
        &self,
        buffer: Bytes,
        _photometric_interpretation: PhotometricInterpretation,
        _jpeg_tables: Option<&[u8]>,
        samples_per_pixel: u16,
        _bits_per_sample: u16,
        lerc_parameters: Option<&[u32]>,
    ) -> AsyncTiffResult<Vec<u8>> {
        // LercParameters[1] is the inner compression type:
        //   0 = none, 1 = deflate, 2 = zstd
        // Decompress the outer wrapper before passing to the LERC decoder.
        let lerc_blob: Vec<u8> = match lerc_parameters.and_then(|p| p.get(1).copied()) {
            Some(1) => {
                let mut decoder = ZlibDecoder::new(Cursor::new(buffer));
                let mut buf = Vec::new();
                decoder.read_to_end(&mut buf)?;
                buf
            }
            Some(2) => {
                let mut decoder = zstd::Decoder::new(Cursor::new(buffer))?;
                let mut buf = Vec::new();
                decoder.read_to_end(&mut buf)?;
                buf
            }
            _ => buffer.to_vec(),
        };

        let info = lerc::get_blob_info(&lerc_blob)
            .map_err(|e| AsyncTiffError::General(format!("LERC get_blob_info failed: {e}")))?;

        // LERC data_type mapping (from LERC C API):
        // 0=i8, 1=u8, 2=i16, 3=u16, 4=i32, 5=u32, 6=f32, 7=f64
        // Invalid float pixels become NaN, as in libtiff; integers keep the decoded value
        let spp = samples_per_pixel as usize;
        match info.data_type {
            0 => decode_lerc::<i8>(&lerc_blob, &info, spp, None),
            1 => decode_lerc::<u8>(&lerc_blob, &info, spp, None),
            2 => decode_lerc::<i16>(&lerc_blob, &info, spp, None),
            3 => decode_lerc::<u16>(&lerc_blob, &info, spp, None),
            4 => decode_lerc::<i32>(&lerc_blob, &info, spp, None),
            5 => decode_lerc::<u32>(&lerc_blob, &info, spp, None),
            6 => decode_lerc::<f32>(&lerc_blob, &info, spp, Some(f32::NAN)),
            7 => decode_lerc::<f64>(&lerc_blob, &info, spp, Some(f64::NAN)),
            _ => Err(AsyncTiffError::General(format!(
                "Unsupported LERC data type: {}",
                info.data_type
            ))),
        }
    }
}

/// A decoder for the LZMA compression method.
#[derive(Debug, Clone)]
#[cfg(feature = "lzma")]
pub struct LZMADecoder;

#[cfg(feature = "lzma")]
impl Decoder for LZMADecoder {
    fn decode_tile(
        &self,
        buffer: Bytes,
        _photometric_interpretation: PhotometricInterpretation,
        _jpeg_tables: Option<&[u8]>,
        _samples_per_pixel: u16,
        _bits_per_sample: u16,
        _lerc_parameters: Option<&[u32]>,
    ) -> AsyncTiffResult<Vec<u8>> {
        use bytes::Buf;
        use lzma_rust2::XzReader;

        let mut reader = XzReader::new(buffer.reader(), false);
        let mut out = Vec::new();
        reader.read_to_end(&mut out)?;
        Ok(out)
    }
}

/// A decoder for the LZW compression method.
#[derive(Debug, Clone)]
pub struct LZWDecoder;

impl Decoder for LZWDecoder {
    fn decode_tile(
        &self,
        buffer: Bytes,
        _photometric_interpretation: PhotometricInterpretation,
        _jpeg_tables: Option<&[u8]>,
        _samples_per_pixel: u16,
        _bits_per_sample: u16,
        _lerc_parameters: Option<&[u32]>,
    ) -> AsyncTiffResult<Vec<u8>> {
        // https://github.com/image-rs/image-tiff/blob/90ae5b8e54356a35e266fb24e969aafbcb26e990/src/decoder/stream.rs#L147
        let mut decoder = weezl::decode::Decoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8);
        let decoded = decoder.decode(&buffer).expect("failed to decode LZW data");
        Ok(decoded)
    }
}

/// A decoder for the JPEG2000 compression method.
#[cfg(feature = "jpeg2k")]
#[derive(Debug, Clone)]
pub struct JPEG2kDecoder;

#[cfg(feature = "jpeg2k")]
impl Decoder for JPEG2kDecoder {
    fn decode_tile(
        &self,
        buffer: Bytes,
        _photometric_interpretation: PhotometricInterpretation,
        _jpeg_tables: Option<&[u8]>,
        _samples_per_pixel: u16,
        _bits_per_sample: u16,
        _lerc_parameters: Option<&[u32]>,
    ) -> AsyncTiffResult<Vec<u8>> {
        let decoder = jpeg2k::DecodeParameters::new();

        let image = jpeg2k::Image::from_bytes_with(&buffer, decoder)?;

        let id = image.get_pixels(None)?;
        match id.data {
            jpeg2k::ImagePixelData::L8(items)
            | jpeg2k::ImagePixelData::La8(items)
            | jpeg2k::ImagePixelData::Rgb8(items)
            | jpeg2k::ImagePixelData::Rgba8(items) => Ok(items),
            jpeg2k::ImagePixelData::L16(items)
            | jpeg2k::ImagePixelData::La16(items)
            | jpeg2k::ImagePixelData::Rgb16(items)
            | jpeg2k::ImagePixelData::Rgba16(items) => Ok(bytemuck::cast_vec(items)),
        }
    }
}

/// A decoder for the WebP compression method.
#[cfg(feature = "webp")]
#[derive(Debug, Clone)]
pub struct WebPDecoder;

#[cfg(feature = "webp")]
impl Decoder for WebPDecoder {
    fn decode_tile(
        &self,
        buffer: Bytes,
        _photometric_interpretation: PhotometricInterpretation,
        _jpeg_tables: Option<&[u8]>,
        samples_per_pixel: u16,
        bits_per_sample: u16,
        _lerc_parameters: Option<&[u32]>,
    ) -> AsyncTiffResult<Vec<u8>> {
        let decoded = webp::Decoder::new(&buffer)
            .decode()
            .ok_or(AsyncTiffError::General("WebP decoding failed".to_string()))?;

        let data = decoded.to_vec();

        // WebP lossy compression may discard fully-opaque alpha channels.
        // If the TIFF expects 4 samples but WebP decoded to 3, expand RGB to RGBA.
        // Only do this for 8-bit data since WebP only supports 8-bit.
        if samples_per_pixel == 4 && bits_per_sample == 8 && !decoded.is_alpha() {
            let mut rgba = Vec::with_capacity(data.len() / 3 * 4);
            for chunk in data.as_chunks::<3>().0 {
                rgba.extend_from_slice(chunk);
                rgba.push(255); // opaque alpha
            }
            Ok(rgba)
        } else {
            Ok(data)
        }
    }
}

/// A decoder for uncompressed data.
#[derive(Debug, Clone)]
pub struct UncompressedDecoder;

impl Decoder for UncompressedDecoder {
    fn decode_tile(
        &self,
        buffer: Bytes,
        _photometric_interpretation: PhotometricInterpretation,
        _jpeg_tables: Option<&[u8]>,
        _samples_per_pixel: u16,
        _bits_per_sample: u16,
        _lerc_parameters: Option<&[u32]>,
    ) -> AsyncTiffResult<Vec<u8>> {
        Ok(buffer.to_vec())
    }
}

/// A decoder for the Zstd compression method.
#[derive(Debug, Clone)]
pub struct ZstdDecoder;

impl Decoder for ZstdDecoder {
    fn decode_tile(
        &self,
        buffer: Bytes,
        _photometric_interpretation: PhotometricInterpretation,
        _jpeg_tables: Option<&[u8]>,
        _samples_per_pixel: u16,
        _bits_per_sample: u16,
        _lerc_parameters: Option<&[u32]>,
    ) -> AsyncTiffResult<Vec<u8>> {
        let mut decoder = zstd::Decoder::new(Cursor::new(buffer))?;
        let mut buf = Vec::new();
        decoder.read_to_end(&mut buf)?;
        Ok(buf)
    }
}

// https://github.com/image-rs/image-tiff/blob/e41159ce058bf193718b017599e2d7d53e9ccc92/src/decoder/image.rs#L552-L604
fn decode_modern_jpeg(
    buf: Bytes,
    photometric_interpretation: PhotometricInterpretation,
    jpeg_tables: Option<&[u8]>,
) -> AsyncTiffResult<Vec<u8>> {
    // image-tiff checks the length of `jpeg_tables` when it reads the IFD.
    if jpeg_tables.is_some_and(|jpeg_tables| jpeg_tables.len() < 2 || buf.len() < 2) {
        return Err(
            TiffError::FormatError(TiffFormatError::InvalidTagValueType(Tag::JPEGTables)).into(),
        );
    }

    // Construct new jpeg_reader wrapping a SmartReader.
    //
    // JPEG compression in TIFF allows saving quantization and/or huffman tables in one central
    // location. These `jpeg_tables` are simply prepended to the remaining jpeg image data. Because
    // these `jpeg_tables` start with a `SOI` (HEX: `0xFFD8`) or __start of image__ marker which is
    // also at the beginning of the remaining JPEG image data and would confuse the JPEG renderer,
    // one of these has to be taken off. In this case the first two bytes of the remaining JPEG
    // data is removed because it follows `jpeg_tables`. Similary, `jpeg_tables` ends with a `EOI`
    // (HEX: `0xFFD9`) or __end of image__ marker, this has to be removed as well (last two bytes
    // of `jpeg_tables`).
    let reader = Cursor::new(buf);

    let mut jpeg_reader = match jpeg_tables {
        Some(jpeg_tables) => {
            let mut reader = reader;
            reader.read_exact(&mut [0; 2])?;

            Box::new(Cursor::new(&jpeg_tables[..jpeg_tables.len() - 2]).chain(reader))
                as Box<dyn Read>
        }
        None => Box::new(reader),
    };

    let mut jpeg_data = Vec::new();
    jpeg_reader.read_to_end(&mut jpeg_data)?;

    // JPEG allows dimensions up to 65535, but zune-jpeg rejects anything over 16384 by default.
    let mut options = DecoderOptions::default()
        .set_max_width(u16::MAX.into())
        .set_max_height(u16::MAX.into());
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(jpeg_data), options);

    // Disable color conversion by setting the output colorspace to the input colorspace, except
    // that YCbCr is converted to RGB, like libtiff does:
    // https://github.com/libsdl-org/libtiff/blob/d23249978a7a99ea2e0752a476611914501577de/libtiff/tif_jpeg.c#L1461-L1479
    decoder.decode_headers()?;
    if let Some(colorspace) = decoder.input_colorspace() {
        let colorspace = match (photometric_interpretation, colorspace) {
            (PhotometricInterpretation::YCbCr, ColorSpace::YCbCr) => ColorSpace::RGB,
            _ => colorspace,
        };
        options = options.jpeg_set_out_colorspace(colorspace);
    }

    decoder.set_options(options);

    let data = decoder.decode()?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOI: &[u8] = &[0xFF, 0xD8];

    fn is_invalid_jpeg_tables(result: &AsyncTiffResult<Vec<u8>>) -> bool {
        matches!(
            result,
            Err(AsyncTiffError::InternalTIFFError(TiffError::FormatError(
                TiffFormatError::InvalidTagValueType(Tag::JPEGTables)
            )))
        )
    }

    #[test]
    fn test_jpeg_tables_shorter_than_marker_is_error() {
        let result = JPEGDecoder.decode_tile(
            Bytes::from_static(SOI),
            PhotometricInterpretation::YCbCr,
            Some(&[0xFF]),
            3,
            8,
            None,
        );
        assert!(is_invalid_jpeg_tables(&result));
    }

    #[test]
    fn test_jpeg_tile_shorter_than_marker_is_error() {
        let result = JPEGDecoder.decode_tile(
            Bytes::from_static(&[0xFF]),
            PhotometricInterpretation::YCbCr,
            Some(SOI),
            3,
            8,
            None,
        );
        assert!(is_invalid_jpeg_tables(&result));
    }

    #[cfg(feature = "lerc")]
    fn decode_lerc_tile(blob: Vec<u8>, samples_per_pixel: u16) -> Vec<u8> {
        LercDecoder
            .decode_tile(
                Bytes::from(blob),
                PhotometricInterpretation::BlackIsZero,
                None,
                samples_per_pixel,
                0,
                None,
            )
            .unwrap()
    }

    #[cfg(feature = "lerc")]
    #[test]
    fn test_lerc_float_mask_is_nan() {
        // 2x2, one band, the second pixel invalid
        let data = [1.5f32, 0.0, 3.5, 4.5];
        let mask = [1, 0, 1, 1];
        let blob = lerc::encode(&data, Some(&mask), 2, 2, 1, 1, 1, 0.0).unwrap();
        let decoded = decode_lerc_tile(blob, 1);
        let values: &[f32] = bytemuck::cast_slice(&decoded);
        assert_eq!(values[0], 1.5);
        assert!(values[1].is_nan());
        assert_eq!(&values[2..], &[3.5, 4.5]);
    }

    #[cfg(feature = "lerc")]
    #[test]
    fn test_lerc_float_mask_covers_every_sample_of_a_pixel() {
        // 2x1, three samples per pixel in one band, the first pixel invalid
        let data = [0.0f64, 0.0, 0.0, 4.0, 5.0, 6.0];
        let mask = [0, 1];
        let blob = lerc::encode(&data, Some(&mask), 2, 1, 3, 1, 1, 0.0).unwrap();
        let decoded = decode_lerc_tile(blob, 3);
        let values: &[f64] = bytemuck::cast_slice(&decoded);
        assert!(values[..3].iter().all(|v| v.is_nan()));
        assert_eq!(&values[3..], &[4.0, 5.0, 6.0]);
    }

    #[cfg(feature = "lerc")]
    #[test]
    fn test_lerc_mask_per_band_is_interleaved() {
        // 2x1, three bands with a mask each, as GDAL writes pixel-interleaved tiles whose bands
        // have NaN in different places. LERC stores the bands one after another.
        let data = [1.0f32, 2.0, 10.0, 0.0, 100.0, 200.0];
        let mask = [1, 1, 1, 0, 1, 1];
        let blob = lerc::encode(&data, Some(&mask), 2, 1, 1, 3, 3, 0.0).unwrap();
        let decoded = decode_lerc_tile(blob, 3);
        let values: &[f32] = bytemuck::cast_slice(&decoded);
        assert_eq!(&values[..4], &[1.0, 10.0, 100.0, 2.0]);
        assert!(values[4].is_nan());
        assert_eq!(values[5], 200.0);
    }

    #[cfg(feature = "lerc")]
    #[test]
    fn test_lerc_integer_mask_keeps_values() {
        let data = [1u16, 2, 3, 4];
        let mask = [1, 0, 1, 1];
        let blob = lerc::encode(&data, Some(&mask), 2, 2, 1, 1, 1, 0.0).unwrap();
        let decoded = decode_lerc_tile(blob, 1);
        let values: &[u16] = bytemuck::cast_slice(&decoded);
        assert_eq!(values.len(), 4);
        assert_eq!(values[0], 1);
        assert_eq!(&values[2..], &[3, 4]);
    }

    #[cfg(feature = "lerc")]
    #[test]
    fn test_lerc_mask_is_uint8_alpha() {
        // An RGBA tile whose alpha band GDAL stored as the LERC mask: three values per pixel
        let data = [10u8, 20, 30, 40, 50, 60];
        let mask = [1, 0];
        let blob = lerc::encode(&data, Some(&mask), 2, 1, 3, 1, 1, 0.0).unwrap();
        // LERC doesn't store the values of masked pixels; they decode as 0, as in GDAL
        assert_eq!(decode_lerc_tile(blob, 4), [10, 20, 30, 255, 0, 0, 0, 0]);

        // A tile with no transparent pixels has no mask
        let blob = lerc::encode(&data, None, 2, 1, 3, 1, 0, 0.0).unwrap();
        assert_eq!(
            decode_lerc_tile(blob, 4),
            [10, 20, 30, 255, 40, 50, 60, 255]
        );
    }
}
