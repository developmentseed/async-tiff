use crate::test::util::open_tiff;
use crate::{DataType, TypedArray};

/// GDAL packs `NBITS=15` data without padding, see `fixtures/other/readme.md`.
#[tokio::test]
async fn test_uint15() {
    let (reader, tiff) = open_tiff("other/uint15_2band_deflate_block16.tif").await;
    let ifd = &tiff.ifds()[0];
    assert_eq!(ifd.bits_per_sample(), &[15, 15]);

    let tile = ifd
        .fetch_tile(1, 0, &reader, Default::default())
        .await
        .unwrap();
    let array = tile.decode(&Default::default()).unwrap();

    assert_eq!(array.shape, [16, 16, 2]);
    assert_eq!(array.data_type, Some(DataType::UInt16));
    let TypedArray::UInt16(values) = array.data() else {
        panic!("expected UInt16");
    };
    let mut expected = Vec::new();
    for y in 0..16 {
        for x in 16..32 {
            for band in 0..2 {
                expected.push(((band * 16 + y) * 32 + x) * 31);
            }
        }
    }
    assert_eq!(values, &expected);
}
