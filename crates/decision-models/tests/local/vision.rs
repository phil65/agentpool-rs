use super::*;

#[test]
fn thumbnail_grid_and_half_even_rounding() {
    assert_eq!(layout(320, 240), ((1, 1), (320, 256)));
    assert_ne!(layout(1600, 900).0, (1, 1));
    assert_eq!(layout(1024, 528).0, (1, 1));
}

#[test]
fn white_thumbnail_has_256_patches_and_64_features() {
    let white = RgbImage::from_pixel(64, 64, image::Rgb([255; 3]));
    let p = Patches::new(white, Model::Omni).unwrap();
    assert_eq!(p.pixels.len(), 1024 * 768);
    assert_eq!(p.shapes, [16, 16]);
    assert_eq!(p.markup.matches("<image>").count(), 64);
    assert_eq!(p.mask[0], 1);
    assert_eq!(p.mask[256], 0);
    assert_eq!(p.pixels[0], 1.);
    assert_eq!(p.pixels[256 * 768], 0.);
}
