use std::sync::Arc;

use bytes::Bytes;

use crate::array::Array;
use crate::decoder::DecoderRegistry;
use crate::error::{AsyncTiffError, AsyncTiffResult, TiffError, TiffUnsupportedError};
use crate::ifd::CompressedBytes;
use crate::predictor::{fix_endianness, unpredict_float, unpredict_hdiff};
use crate::reader::Endianness;
use crate::tags::{Compression, PhotometricInterpretation, PlanarConfiguration, Predictor};
use crate::DataType;

/// A TIFF Tile response.
///
/// This contains the required information to decode the tile. Decoding is separated from fetching
/// so that sync and async operations can be separated and non-blocking.
///
/// This is returned by `fetch_tile`.
///
/// A strip of a stripped tiff is an image-width, rows-per-strip tile.
#[derive(Debug, Clone)]
pub struct Tile {
    pub(crate) x: usize,
    pub(crate) y: usize,
    pub(crate) data_type: Option<DataType>,
    pub(crate) samples_per_pixel: u16,
    pub(crate) bits_per_sample: u16,
    pub(crate) endianness: Endianness,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) planar_configuration: PlanarConfiguration,
    pub(crate) predictor: Predictor,
    pub(crate) compressed_bytes: CompressedBytes,
    pub(crate) compression_method: Compression,
    pub(crate) photometric_interpretation: PhotometricInterpretation,
    pub(crate) jpeg_tables: Option<Bytes>,
    /// LERC parameters from the LercParameters tag: [version, compression_type, ...]
    /// compression_type: 0 = none, 1 = deflate, 2 = zstd
    pub(crate) lerc_parameters: Option<Arc<[u32]>>,
}

impl Tile {
    /// The column index of this tile.
    pub fn x(&self) -> usize {
        self.x
    }

    /// The row index of this tile.
    pub fn y(&self) -> usize {
        self.y
    }

    /// Access the compressed bytes underlying this tile.
    ///
    /// Note that [`Bytes`] is reference-counted, so it is very cheap to clone if needed.
    pub fn compressed_bytes(&self) -> &CompressedBytes {
        &self.compressed_bytes
    }

    /// Access the compression tag representing this tile.
    pub fn compression_method(&self) -> Compression {
        self.compression_method
    }

    /// Access the photometric interpretation tag representing this tile.
    pub fn photometric_interpretation(&self) -> PhotometricInterpretation {
        self.photometric_interpretation
    }

    /// Access the JPEG Tables, if any, from the IFD producing this tile.
    ///
    /// Note that [`Bytes`] is reference-counted, so it is very cheap to clone if needed.
    pub fn jpeg_tables(&self) -> Option<&Bytes> {
        self.jpeg_tables.as_ref()
    }

    /// Decode this tile to an [`Array`].
    ///
    /// Decoding is separate from data fetching so that sync and async operations do not block the
    /// same runtime.
    pub fn decode(self, decoder_registry: &DecoderRegistry) -> AsyncTiffResult<Array> {
        let decoder = decoder_registry
            .as_ref()
            .get(&self.compression_method)
            .ok_or(TiffError::UnsupportedError(
                TiffUnsupportedError::UnsupportedCompression(self.compression_method),
            ))?;

        let samples = self.samples_per_pixel as usize;
        let bits_per_sample = self.bits_per_sample;
        // tile_width is the full encoded tile width — predictor must use this, not the cropped width
        let tile_width = self.width as usize;

        let row_samples = match &self.compressed_bytes {
            CompressedBytes::Chunky(_) => tile_width * samples,
            CompressedBytes::Planar(_) => tile_width,
        };
        let packed = self.has_packed_samples();
        if packed && self.predictor != Predictor::None {
            // Predictors are only defined for whole-byte samples.
            return Err(AsyncTiffError::General(format!(
                "Predictor {:?} is not supported with {bits_per_sample}-bit samples",
                self.predictor
            )));
        }

        let mut decoded_tile = match &self.compressed_bytes {
            CompressedBytes::Chunky(bytes) => decoder.decode_tile(
                bytes.clone(),
                self.photometric_interpretation,
                self.jpeg_tables.as_deref(),
                self.samples_per_pixel,
                bits_per_sample,
                self.lerc_parameters.as_deref(),
            )?,
            CompressedBytes::Planar(plane_bytes) => {
                // Decode each component plane separately and concatenate
                // Pre-allocate buffer: planes × height × bytes_per_row
                let bytes_per_row = if packed {
                    packed_row_len(row_samples, bits_per_sample)
                } else {
                    row_samples * (bits_per_sample as usize).div_ceil(8)
                };
                let num_planes = plane_bytes.len();
                let total_size = num_planes * (self.height as usize) * bytes_per_row;
                let mut result = Vec::with_capacity(total_size);

                for plane_data in plane_bytes {
                    let decoded_plane = decoder.decode_tile(
                        plane_data.clone(),
                        self.photometric_interpretation,
                        self.jpeg_tables.as_deref(),
                        1,
                        bits_per_sample,
                        self.lerc_parameters.as_deref(),
                    )?;
                    result.extend_from_slice(&decoded_plane);
                }

                debug_assert_eq!(result.len(), total_size);
                result
            }
        };

        // Reverse predictor on the full encoded tile width, then crop afterward.
        let stride: usize = match &self.compressed_bytes() {
            CompressedBytes::Chunky(_) => samples,
            CompressedBytes::Planar(_) => 1, // band or tile interleave
        };
        let decoded = match self.predictor {
            Predictor::None if packed => {
                unpack_samples(&decoded_tile, row_samples, bits_per_sample)
            }
            Predictor::None => {
                fix_endianness(&mut decoded_tile, self.endianness, bits_per_sample);
                decoded_tile
            }
            Predictor::Horizontal => unpredict_hdiff(
                decoded_tile,
                self.endianness,
                stride,
                bits_per_sample,
                tile_width,
            ),
            Predictor::FloatingPoint => {
                unpredict_float(decoded_tile, stride, bits_per_sample, tile_width)?
            }
        };

        let num_planes = match &self.compressed_bytes {
            CompressedBytes::Chunky(_) => self.samples_per_pixel as usize,
            CompressedBytes::Planar(plane_bytes) => plane_bytes.len(),
        };
        let shape = infer_shape(
            self.planar_configuration,
            self.width as _,
            self.height as _,
            num_planes,
        );
        Array::try_new(decoded, shape, self.data_type)
    }

    /// Whether the decompressed data holds unsigned samples that don't fill whole native integers,
    /// such as the 15-bit samples written by GDAL with `NBITS=15`.
    ///
    /// Image codecs (JPEG, WebP, ...) already return whole integers. 1-bit data is expanded in
    /// [`Array::try_new`].
    fn has_packed_samples(&self) -> bool {
        matches!(
            self.data_type,
            Some(DataType::UInt8 | DataType::UInt16 | DataType::UInt32)
        ) && !matches!(self.bits_per_sample, 8 | 16 | 32)
            && matches!(
                self.compression_method,
                Compression::None
                    | Compression::LZW
                    | Compression::Deflate
                    | Compression::OldDeflate
                    | Compression::PackBits
                    | Compression::LZMA
                    | Compression::ZSTD
            )
    }
}

/// The number of bytes in a row of packed samples. Each row is padded to a byte boundary.
fn packed_row_len(row_samples: usize, bits_per_sample: u16) -> usize {
    (row_samples * bits_per_sample as usize).div_ceil(8)
}

/// Widen packed unsigned samples of 2 to 31 bits to native-endian `u8`, `u16` or `u32`.
///
/// Samples are packed from the most significant bit down, independent of the file's byte order.
fn unpack_samples(data: &[u8], row_samples: usize, bits_per_sample: u16) -> Vec<u8> {
    let bits = bits_per_sample as usize;
    let out_size = bits.div_ceil(8).next_power_of_two();
    let mask = (1u64 << bits) - 1;

    let mut out = Vec::with_capacity(data.len() * 8 / bits * out_size);
    for row in data.chunks_exact(packed_row_len(row_samples, bits_per_sample).max(1)) {
        let mut bytes = row.iter();
        let mut buffer = 0u64;
        let mut available = 0;
        for _ in 0..row_samples {
            while available < bits {
                buffer = (buffer << 8) | u64::from(*bytes.next().expect("row holds all samples"));
                available += 8;
            }
            available -= bits;
            let value = ((buffer >> available) & mask) as u32;
            match out_size {
                1 => out.push(value as u8),
                2 => out.extend_from_slice(&(value as u16).to_ne_bytes()),
                _ => out.extend_from_slice(&value.to_ne_bytes()),
            }
        }
    }
    out
}

fn infer_shape(
    planar_configuration: PlanarConfiguration,
    width: usize,
    height: usize,
    samples_per_pixel: usize,
) -> [usize; 3] {
    match planar_configuration {
        PlanarConfiguration::Chunky => [height, width, samples_per_pixel],
        PlanarConfiguration::Planar => [samples_per_pixel, height, width],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpack_samples_skips_row_padding() {
        // Two rows of three 3-bit samples, each padded from 9 to 16 bits.
        let data = [0b1010_0111, 0b0000_0000, 0b0101_1100, 0b1000_0000];
        assert_eq!(unpack_samples(&data, 3, 3), [5, 1, 6, 2, 7, 1]);
    }

    #[test]
    fn unpack_samples_widens_to_native_integers() {
        let data = [0xAB, 0xCD, 0xEF];
        let expected = [0xABCu16, 0xDEF].map(u16::to_ne_bytes).concat();
        assert_eq!(unpack_samples(&data, 2, 12), expected);

        let data = [0x12, 0x34, 0x5A, 0xBC, 0xDE];
        let expected = [0x12345u32, 0xABCDE].map(u32::to_ne_bytes).concat();
        assert_eq!(unpack_samples(&data, 2, 20), expected);
    }
}
