use image::{Pixel, RgbaImage};

pub fn rgb_to_bgr(image: &mut RgbaImage) {
    image.pixels_mut().for_each(|v| {
        let slice = v.channels();
        *v = *image::Rgba::from_slice(&[slice[2], slice[1], slice[0], slice[3]]);
    });
}

macro_rules! make_unknown_error {
    ($from:ty, $to:ty) => {
        impl From<$from> for $to {
            fn from(value: $from) -> Self {
                <$to>::Unknown(value.to_string())
            }
        }
    };
}

pub(crate) use make_unknown_error;

/// Formats a path for display. On Windows, removes the verbatim prefix: `\\?\C:\Music` becomes
/// `C:\Music` and `\\?\UNC\server\share` becomes `\\server\share`. Don't use the result for file
/// I/O, since it loses verbatim long-path support.
pub fn display_path(path: &std::path::Path) -> String {
    display_path_str(&path.display().to_string())
}

/// [`display_path`] for a string.
pub fn display_path_str(path: &str) -> String {
    if cfg!(windows) {
        strip_verbatim_prefix(path)
    } else {
        path.to_string()
    }
}

fn strip_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = path.strip_prefix(r"\\?\")
        && rest.as_bytes().get(1) == Some(&b':')
        && rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
    {
        return rest.to_string();
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::strip_verbatim_prefix;

    #[test]
    fn verbatim_prefixes_are_hidden_for_display() {
        assert_eq!(
            strip_verbatim_prefix(r"\\?\UNC\localhost\MusicTest\a.opus"),
            r"\\localhost\MusicTest\a.opus"
        );
        assert_eq!(
            strip_verbatim_prefix(r"\\?\C:\Music\a.flac"),
            r"C:\Music\a.flac"
        );
        assert_eq!(
            strip_verbatim_prefix(r"\\?\Volume{0000}\a.flac"),
            r"\\?\Volume{0000}\a.flac"
        );
        assert_eq!(strip_verbatim_prefix(r"D:\a.flac"), r"D:\a.flac");
    }
}
