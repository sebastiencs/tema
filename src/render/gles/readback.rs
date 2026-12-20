use khronos_types::gl;

pub(super) fn swap_rgba_to_bgra_row(row: &mut [u8]) {
    for px in row.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
}

/// Copy a FlipY framebuffer into top-left rows.
///
/// `y` is the framebuffer y of the visual top, matching [`framebuffer_rect_for_target`] for
/// [`OutputPresentationTransform::FlipY`]. GLES2 has no `GL_PACK_ROW_LENGTH`, so each row is read
/// separately and padding in `dst` is left unchanged. The caller keeps this off the KMS submission
/// path.
pub(crate) fn read_flip_y_framebuffer(
    framebuffer: gl::GLuint,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    dst_stride: usize,
    dst: &mut [u8],
    supports_read_format_bgra: bool,
) -> bool {
    if width <= 0 || height <= 0 {
        return false;
    }
    let row_bytes = (width as usize).saturating_mul(4);
    if dst_stride < row_bytes {
        return false;
    }
    let Some(needed) = dst_stride.checked_mul(height as usize) else {
        return false;
    };
    if dst.len() < needed {
        return false;
    }
    unsafe {
        let mut previous_framebuffer = 0;
        let mut previous_alignment = 4;
        gl::GetIntegerv(gl::FRAMEBUFFER_BINDING as _, &mut previous_framebuffer);
        gl::GetIntegerv(gl::PACK_ALIGNMENT as _, &mut previous_alignment);
        gl::BindFramebuffer(gl::FRAMEBUFFER as _, framebuffer);
        gl::PixelStorei(gl::PACK_ALIGNMENT as _, 1);
        gl::Finish();
        super::drain_gl_errors();

        let use_bgra = if supports_read_format_bgra {
            true
        } else {
            let mut impl_fmt: gl::GLint = 0;
            let mut impl_type: gl::GLint = 0;
            gl::GetIntegerv(gl::IMPLEMENTATION_COLOR_READ_FORMAT as _, &mut impl_fmt);
            gl::GetIntegerv(gl::IMPLEMENTATION_COLOR_READ_TYPE as _, &mut impl_type);
            super::drain_gl_errors();
            impl_fmt == gl::BGRA_EXT as gl::GLint && impl_type == gl::UNSIGNED_BYTE as gl::GLint
        };

        let mut read_rows = |format: gl::GLenum, swap: bool| -> (bool, i32) {
            for row in 0..height {
                let dst_start = (row as usize).saturating_mul(dst_stride);
                gl::ReadPixels(
                    x,
                    y.saturating_add(row),
                    width,
                    1,
                    format,
                    gl::UNSIGNED_BYTE as _,
                    dst[dst_start..].as_mut_ptr().cast(),
                );
                if gl::GetError() != gl::NO_ERROR as gl::Enum {
                    return (false, row);
                }
                if swap {
                    swap_rgba_to_bgra_row(&mut dst[dst_start..dst_start + row_bytes]);
                }
            }
            (true, height)
        };

        let ok = if use_bgra {
            let (ok, failed_row) = read_rows(gl::BGRA_EXT as _, false);
            if !ok && failed_row == 0 {
                super::drain_gl_errors();
                read_rows(gl::RGBA as _, true).0
            } else {
                ok
            }
        } else {
            read_rows(gl::RGBA as _, true).0
        };

        gl::PixelStorei(gl::PACK_ALIGNMENT as _, previous_alignment);
        gl::BindFramebuffer(gl::FRAMEBUFFER as _, previous_framebuffer as gl::GLuint);
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::swap_rgba_to_bgra_row;

    #[test]
    fn swap_rgba_to_bgra_row_swaps_red_and_blue_channels() {
        let mut row = [10, 20, 30, 40, 50, 60, 70, 80, 0xaa, 0xbb];
        swap_rgba_to_bgra_row(&mut row[..8]);
        assert_eq!(row, [30, 20, 10, 40, 70, 60, 50, 80, 0xaa, 0xbb]);
    }
}
