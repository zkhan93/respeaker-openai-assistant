//! The pinned whisper.cpp model catalogue, and where models live.
//!
//! **Byte for byte the Mac's `ModelCatalog.swift`** (AD-21): same files, same
//! sizes, same SHA-256s, same words. A model downloaded on one platform is the
//! model the other would have downloaded, and the two windows describe it the
//! same way. Change both or neither.
//!
//! Models live in `~/.cache/raneen/models` (`RANEEN_MODEL_DIR` overrides) —
//! the second place the core itself looks, so a model fetched here is also the
//! one a bare `raneen-core serve` finds.

use std::path::PathBuf;

pub const REPOSITORY: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/";

/// The model the Mac app ships inside its bundle. Linux has no bundle yet, so
/// it is the one the first-run banner offers to fetch.
pub const DEFAULT_MODEL: &str = "ggml-base.en-q5_1.bin";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Model {
    pub filename: &'static str,
    pub title: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
    pub multilingual: bool,
    pub detail: &'static str,
}

impl Model {
    pub fn url(&self) -> String {
        format!("{REPOSITORY}{}", self.filename)
    }

    pub fn path(&self) -> PathBuf {
        models_dir().join(self.filename)
    }

    /// Installed means present at the catalogue size. A partial download is
    /// written to a `.part` file and renamed only after its hash checks out,
    /// so a file at the right size is a verified one.
    pub fn is_installed(&self) -> bool {
        std::fs::metadata(self.path())
            .map(|m| m.len() == self.bytes)
            .unwrap_or(false)
    }

    pub fn size_label(&self) -> String {
        let mb = self.bytes as f64 / 1_000_000.0;
        if mb >= 1000.0 {
            format!("{:.1} GB", mb / 1000.0)
        } else {
            format!("{mb:.0} MB")
        }
    }
}

pub fn models_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("RANEEN_MODEL_DIR") {
        return PathBuf::from(dir);
    }
    gtk::glib::home_dir().join(".cache/raneen/models")
}

pub fn find(filename: &str) -> Option<&'static Model> {
    ALL.iter().find(|m| m.filename == filename)
}

pub const ALL: &[Model] = &[
    Model {
        filename: "ggml-tiny.en-q5_1.bin",
        title: "Tiny · English",
        bytes: 32_166_155,
        sha256: "c77c5766f1cef09b6b7d47f21b546cbddd4157886b3b5d6d4f709e91e66c7c2b",
        multilingual: false,
        detail: "Fastest, and the least accurate. Fine for short commands.",
    },
    Model {
        filename: "ggml-base.en-q5_1.bin",
        title: "Base · English",
        bytes: 59_721_011,
        sha256: "4baf70dd0d7c4247ba2b81fafd9c01005ac77c2f9ef064e00dcf195d0e2fdd2f",
        multilingual: false,
        detail: "The recommended start. Dependable in a quiet room.",
    },
    Model {
        filename: "ggml-small.en-q5_1.bin",
        title: "Small · English",
        bytes: 190_098_681,
        sha256: "bfdff4894dcb76bbf647d56263ea2a96645423f1669176f4844a1bf8e478ad30",
        multilingual: false,
        detail: "Clearly better on names, punctuation and accented speech.",
    },
    Model {
        filename: "ggml-medium.en-q5_0.bin",
        title: "Medium · English",
        bytes: 539_225_533,
        sha256: "76733e26ad8fe1c7a5bf7531a9d41917b2adc0f20f2e4f5531688a8c6cd88eb0",
        multilingual: false,
        detail: "Close to the large models on English, at a third of the size.",
    },
    Model {
        filename: "ggml-tiny-q5_1.bin",
        title: "Tiny",
        bytes: 32_152_673,
        sha256: "818710568da3ca15689e31a743197b520007872ff9576237bda97bd1b469c3d7",
        multilingual: true,
        detail: "Every language, but too small to be reliable in most of them.",
    },
    Model {
        filename: "ggml-base-q5_1.bin",
        title: "Base",
        bytes: 59_707_625,
        sha256: "422f1ae452ade6f30a004d7e5c6a43195e4433bc370bf23fac9cc591f01a8898",
        multilingual: true,
        detail: "The smallest model worth using for a language other than English.",
    },
    Model {
        filename: "ggml-small-q5_1.bin",
        title: "Small",
        bytes: 190_085_487,
        sha256: "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb",
        multilingual: true,
        detail: "A reasonable balance for everyday multilingual dictation.",
    },
    Model {
        filename: "ggml-medium-q5_0.bin",
        title: "Medium",
        bytes: 539_212_467,
        sha256: "19fea4b380c3a618ec4723c3eef2eb785ffba0d0538cf43f8f235e7b3b34220f",
        multilingual: true,
        detail: "Strong across languages. Slower per turn than Small.",
    },
    Model {
        filename: "ggml-large-v3-turbo-q5_0.bin",
        title: "Large v3 Turbo",
        bytes: 574_041_195,
        sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
        multilingual: true,
        detail: "Near-large accuracy with a much shorter decode. The best heavy choice.",
    },
    Model {
        filename: "ggml-large-v3-q5_0.bin",
        title: "Large v3",
        bytes: 1_081_140_203,
        sha256: "d75795ecff3f83b5faa89d1900604ad8c780abd5739fae406de19f23ecd98ad1",
        multilingual: true,
        detail: "The most accurate model here, and the slowest to answer.",
    },
    Model {
        filename: "ggml-large-v3-turbo.bin",
        title: "Large v3 Turbo · full precision",
        bytes: 1_624_555_275,
        sha256: "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69",
        multilingual: true,
        detail: "Unquantised Turbo. Three times the disk for a marginal gain.",
    },
    Model {
        filename: "ggml-large-v3.bin",
        title: "Large v3 · full precision",
        bytes: 3_095_033_483,
        sha256: "64d182b440b98d5203c4f9bd541544d84c605196c4f7b845dfa11fb23594d1e2",
        multilingual: true,
        detail: "Everything the model has, resident in memory while it runs.",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_model_is_in_the_catalogue() {
        assert!(find(DEFAULT_MODEL).is_some());
    }

    #[test]
    fn filenames_are_unique_and_hashes_are_sha256() {
        let mut names: Vec<_> = ALL.iter().map(|m| m.filename).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), ALL.len());
        for model in ALL {
            assert_eq!(model.sha256.len(), 64, "{}", model.filename);
            assert!(model.sha256.chars().all(|c| c.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn english_only_models_say_so_in_the_filename() {
        // The core keys `.en` behaviour off the filename; a catalogue entry
        // marked English-only without `.en` would get the wrong language flag.
        for model in ALL {
            assert_eq!(model.filename.contains(".en"), !model.multilingual);
        }
    }

    #[test]
    fn sizes_read_like_a_file_manager() {
        assert_eq!(find(DEFAULT_MODEL).unwrap().size_label(), "60 MB");
        assert_eq!(find("ggml-large-v3.bin").unwrap().size_label(), "3.1 GB");
    }
}
