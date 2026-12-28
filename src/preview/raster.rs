//! Unpack the helper's capped PNG into an RGBA buffer on a worker. No file,
//! parser or untrusted compressed data needs to be passed to the GTK thread.
use super::Error;
use png::{BitDepth, ColorType, Decoder, Limits, Transformations};
use std::io::Cursor;

#[derive(Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}
impl Frame {
    pub fn decode(bytes: &[u8], maximum: u32) -> Result<Self, Error> {
        if bytes.len() as u64 > super::RENDER_LIMIT {
            return Err(Error::TooLarge);
        }
        let mut decoder = Decoder::new_with_limits(
            Cursor::new(bytes),
            Limits {
                bytes: 24 * 1024 * 1024,
            },
        );
        decoder.set_ignore_text_chunk(true);
        decoder.set_ignore_iccp_chunk(true);
        decoder.set_transformations(Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().map_err(|_| Error::Decode)?;
        let info = reader.info();
        let (width, height) = info.size();
        if width == 0
            || height == 0
            || width.max(height) > maximum.min(1600)
            || info.animation_control.is_some()
        {
            return Err(Error::Decode);
        }
        let size = reader
            .output_buffer_size()
            .filter(|n| *n <= (width * height * 4) as usize)
            .ok_or(Error::Decode)?;
        let mut output = vec![0; size];
        let frame = reader.next_frame(&mut output).map_err(|_| Error::Decode)?;
        reader.finish().map_err(|_| Error::Decode)?;
        if frame.width != width
            || frame.height != height
            || frame.bit_depth != BitDepth::Eight
            || frame.buffer_size() != size
        {
            return Err(Error::Decode);
        }
        let length = (width * height * 4) as usize;
        let rgba = if frame.color_type == ColorType::Rgba {
            output
        } else {
            let mut rgba = Vec::with_capacity(length);
            match frame.color_type {
                ColorType::Rgb => {
                    for p in output.as_chunks::<3>().0 {
                        rgba.extend_from_slice(&[p[0], p[1], p[2], 255]);
                    }
                }
                ColorType::GrayscaleAlpha => {
                    for p in output.as_chunks::<2>().0 {
                        rgba.extend_from_slice(&[p[0], p[0], p[0], p[1]]);
                    }
                }
                ColorType::Grayscale => {
                    for gray in output {
                        rgba.extend_from_slice(&[gray, gray, gray, 255]);
                    }
                }
                _ => return Err(Error::Decode),
            }
            rgba
        };
        if rgba.len() != length {
            return Err(Error::Decode);
        }
        Ok(Self {
            width,
            height,
            rgba,
        })
    }
}
