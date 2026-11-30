// Still images of the mirror window, saved as PNG.
use std::path::Path;

use crate::{Error, Result};

// Tightly packed 32-bit BGRA pixels with opaque alpha.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

pub fn save_png(path: &Path, image: &Image) -> Result<()> {
    let stride = image.width * 4;
    if image.width == 0
        || image.height == 0
        || image.pixels.len() != (stride * image.height) as usize
    {
        return Err(Error::Media(
            "imagen vacía o con un tamaño incoherente".into(),
        ));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let written = (|| -> Result<()> {
        let file = std::io::BufWriter::new(std::fs::File::create(path)?);
        let mut encoder = png::Encoder::new(file, image.width, image.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| Error::Media(format!("PNG: {e}")))?;
        let mut rgba = image.pixels.clone();
        for px in rgba.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        writer
            .write_image_data(&rgba)
            .map_err(|e| Error::Media(format!("PNG: {e}")))?;
        writer
            .finish()
            .map_err(|e| Error::Media(format!("PNG: {e}")))?;
        Ok(())
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(path);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_a_png() {
        let image = Image {
            width: 2,
            height: 1,
            pixels: vec![255, 0, 0, 255, 0, 0, 255, 255],
        };
        let path = std::env::temp_dir().join(format!("rustplay-{}.png", uuid::Uuid::new_v4()));
        save_png(&path, &image).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.starts_with(b"\x89PNG"));
        let _ = std::fs::remove_file(path);
    }
}
