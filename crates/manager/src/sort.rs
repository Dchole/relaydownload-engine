//! Sorting downloads into folders by type: Video, Music, Documents,
//! Compressed and Programs inside the download folder (each can be moved
//! elsewhere in the settings); anything else stays in the download folder.

use serde::{Deserialize, Serialize};

/// What kind of file a download is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    Video,
    Music,
    Documents,
    Archives,
    Programs,
    Other,
}

impl Category {
    /// The types that get a folder of their own.
    pub const SORTED: [Category; 5] = [
        Category::Video,
        Category::Music,
        Category::Documents,
        Category::Archives,
        Category::Programs,
    ];

    /// The type's name, which is also its folder's usual name.
    pub fn name(self) -> &'static str {
        match self {
            Category::Video => "Video",
            Category::Music => "Music",
            Category::Documents => "Documents",
            Category::Archives => "Compressed",
            Category::Programs => "Programs",
            Category::Other => "Other",
        }
    }

    /// From a file name's extension.
    pub fn of_name(name: &str) -> Category {
        let Some((stem, ext)) = name.rsplit_once('.') else {
            return Category::Other;
        };
        if stem.is_empty() {
            return Category::Other; // ".bashrc"
        }
        match ext.to_ascii_lowercase().as_str() {
            "mp4" | "mkv" | "avi" | "mov" | "webm" | "wmv" | "flv" | "m4v" | "mpg" | "mpeg"
            | "ts" | "3gp" | "ogv" | "vob" | "m2ts" => Category::Video,
            "mp3" | "flac" | "wav" | "aac" | "ogg" | "oga" | "opus" | "m4a" | "wma" | "aiff"
            | "aif" | "alac" | "mka" | "mid" | "midi" => Category::Music,
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp"
            | "txt" | "rtf" | "epub" | "mobi" | "azw3" | "djvu" | "md" | "csv" | "html" | "htm"
            | "xps" | "pages" | "numbers" | "key" => Category::Documents,
            "zip" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2" | "tbz2" | "xz" | "txz" | "zst"
            | "lz" | "lzma" | "cab" | "iso" | "img" | "dmg" => Category::Archives,
            "exe" | "msi" | "msix" | "msixbundle" | "appx" | "appxbundle" | "apk" | "xapk"
            | "deb" | "rpm" | "pkg" | "appimage" | "flatpak" | "snap" | "bat" | "cmd" | "sh"
            | "run" | "jar" => Category::Programs,
            _ => Category::Other,
        }
    }

    /// From a MIME type such as `video/mp4` (parameters left out).
    pub fn of_mime(mime: &str) -> Category {
        let mime = mime
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let (kind, sub) = mime.split_once('/').unwrap_or((&mime, ""));
        match (kind, sub) {
            ("video", _) => Category::Video,
            ("audio", _) => Category::Music,
            ("text", _) => Category::Documents,
            ("application", "pdf" | "msword" | "rtf" | "epub+zip") => Category::Documents,
            ("application", s)
                if s.starts_with("vnd.openxmlformats-officedocument")
                    || s.starts_with("vnd.ms-excel")
                    || s.starts_with("vnd.ms-powerpoint")
                    || s.starts_with("vnd.oasis.opendocument") =>
            {
                Category::Documents
            }
            (
                "application",
                "zip" | "x-zip-compressed" | "x-rar-compressed" | "vnd.rar" | "x-7z-compressed"
                | "x-tar" | "gzip" | "x-gzip" | "x-bzip2" | "x-xz" | "zstd" | "x-iso9660-image"
                | "x-apple-diskimage",
            ) => Category::Archives,
            (
                "application",
                "x-msdownload"
                | "x-msdos-program"
                | "x-msi"
                | "x-ms-installer"
                | "vnd.microsoft.portable-executable"
                | "vnd.android.package-archive"
                | "vnd.debian.binary-package"
                | "x-debian-package"
                | "x-rpm"
                | "x-redhat-package-manager"
                | "vnd.appimage"
                | "java-archive",
            ) => Category::Programs,
            _ => Category::Other,
        }
    }

    /// From the name, else from what the server says it is.
    pub fn of_file(name: &str, mime: Option<&str>) -> Category {
        match Category::of_name(name) {
            Category::Other => mime.map_or(Category::Other, Category::of_mime),
            c => c,
        }
    }

    /// A torrent's (or any set of files') type: that of the largest file.
    pub fn of_files<'a>(files: impl IntoIterator<Item = (&'a str, u64)>) -> Category {
        files
            .into_iter()
            .max_by_key(|&(_, size)| size)
            .map_or(Category::Other, |(name, _)| Category::of_name(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_come_from_names_then_mime_types() {
        assert_eq!(Category::of_name("Film.2024.1080p.MKV"), Category::Video);
        assert_eq!(Category::of_name("song.flac"), Category::Music);
        assert_eq!(Category::of_name("report.pdf"), Category::Documents);
        assert_eq!(Category::of_name("linux.iso"), Category::Archives);
        assert_eq!(Category::of_name("setup.exe"), Category::Programs);
        assert_eq!(Category::of_name("README"), Category::Other);
        assert_eq!(Category::of_name(".zip"), Category::Other);

        assert_eq!(
            Category::of_file("download", Some("video/mp4")),
            Category::Video
        );
        assert_eq!(
            Category::of_file("get.php", Some("application/x-msdownload")),
            Category::Programs
        );
        assert_eq!(
            Category::of_file("file", Some("application/zip; charset=binary")),
            Category::Archives
        );
        // The name wins over a generic type.
        assert_eq!(
            Category::of_file("a.mp3", Some("application/octet-stream")),
            Category::Music
        );
        assert_eq!(
            Category::of_file("blob", Some("application/octet-stream")),
            Category::Other
        );
    }

    #[test]
    fn a_set_of_files_goes_by_its_largest() {
        let files = [
            ("Film/sample.mkv", 10),
            ("Film/film.mkv", 900),
            ("Film/info.txt", 1),
        ];
        assert_eq!(Category::of_files(files), Category::Video);
        assert_eq!(Category::of_files([]), Category::Other);
    }
}
