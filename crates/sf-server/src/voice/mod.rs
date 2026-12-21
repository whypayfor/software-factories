//! Pinned voice dictation model manifest and on-disk file checks.

use std::path::{Path, PathBuf};

/// One file belonging to a voice model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceFile {
    /// File name within the model directory.
    pub name: &'static str,
    /// Exact expected size in bytes.
    pub bytes: u64,
    /// Expected lowercase hexadecimal SHA-256 digest.
    pub sha256: &'static str,
}

/// A pinned voice model manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceManifest {
    /// Stable model identifier.
    pub id: &'static str,
    /// Display name shown to users.
    pub name: &'static str,
    /// Upstream repository that publishes the files.
    pub repository: &'static str,
    /// Pinned upstream revision.
    pub revision: &'static str,
    /// Licence identifier.
    pub license: &'static str,
    /// Required attribution text.
    pub attribution: &'static str,
    /// Files that make up the model.
    pub files: &'static [VoiceFile],
}

impl VoiceManifest {
    /// Returns the total size of all files in bytes.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|file| file.bytes).sum()
    }

    /// Finds a manifest file by its exact name.
    #[must_use]
    pub fn file(&self, name: &str) -> Option<&'static VoiceFile> {
        self.files.iter().find(|file| file.name == name)
    }

    /// Returns the on-disk path of `file`.
    #[must_use]
    pub fn file_path(&self, voice_dir: &Path, direct: bool, file: &VoiceFile) -> PathBuf {
        if direct {
            voice_dir.join(file.name)
        } else {
            voice_dir.join(self.id).join(self.revision).join(file.name)
        }
    }

    /// Checks whether every manifest file exists as a regular file of the expected size.
    #[must_use]
    pub fn is_installed(&self, voice_dir: &Path, direct: bool) -> bool {
        self.files.iter().all(|file| {
            let path = self.file_path(voice_dir, direct, file);
            std::fs::metadata(path)
                .is_ok_and(|metadata| metadata.is_file() && metadata.len() == file.bytes)
        })
    }
}

static PINNED_FILES: &[VoiceFile] = &[
    VoiceFile {
        name: "encoder-model.int8.onnx",
        bytes: 636_386_400,
        sha256: "e8d4ad9e39f32d3fa75d7b688bd125fb9e4e471f84ef633254d8407982c80642",
    },
    VoiceFile {
        name: "decoder_joint-model.int8.onnx",
        bytes: 23_543_873,
        sha256: "d72f8bc415771d70a03ce0bc5cb4d585ea1affb38d6c8177b44552915e5863b6",
    },
    VoiceFile {
        name: "vocab.txt",
        bytes: 93_939,
        sha256: "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
    },
];

static PINNED: VoiceManifest = VoiceManifest {
    id: "parakeet-tdt-0.6b-v3-int8",
    name: "Parakeet TDT 0.6B v3",
    repository: "istupakov/parakeet-tdt-0.6b-v3-onnx",
    revision: "2b137ccbd5ba5421c1e1391a227af0ab94a9beb5",
    license: "CC-BY-4.0",
    attribution: "NVIDIA Parakeet TDT 0.6B v3, licensed under CC BY 4.0; ONNX export by istupakov",
    files: PINNED_FILES,
};

/// Returns the pinned voice model manifest.
#[must_use]
pub fn pinned() -> &'static VoiceManifest {
    &PINNED
}

#[cfg(test)]
mod tests {
    use super::pinned;

    #[test]
    fn pinned_manifest_has_expected_total_and_files() {
        let manifest = pinned();
        assert_eq!(manifest.id, "parakeet-tdt-0.6b-v3-int8");
        assert_eq!(manifest.name, "Parakeet TDT 0.6B v3");
        assert_eq!(manifest.repository, "istupakov/parakeet-tdt-0.6b-v3-onnx");
        assert_eq!(
            manifest.revision,
            "2b137ccbd5ba5421c1e1391a227af0ab94a9beb5"
        );
        assert_eq!(manifest.license, "CC-BY-4.0");
        assert_eq!(
            manifest.attribution,
            "NVIDIA Parakeet TDT 0.6B v3, licensed under CC BY 4.0; ONNX export by istupakov"
        );
        assert_eq!(manifest.total_bytes(), 660_024_212);
        assert_eq!(manifest.files.len(), 3);
        assert_eq!(manifest.files[0].name, "encoder-model.int8.onnx");
        assert_eq!(manifest.files[0].bytes, 636_386_400);
        assert_eq!(
            manifest.files[0].sha256,
            "e8d4ad9e39f32d3fa75d7b688bd125fb9e4e471f84ef633254d8407982c80642"
        );
        assert_eq!(manifest.files[1].name, "decoder_joint-model.int8.onnx");
        assert_eq!(manifest.files[1].bytes, 23_543_873);
        assert_eq!(
            manifest.files[1].sha256,
            "d72f8bc415771d70a03ce0bc5cb4d585ea1affb38d6c8177b44552915e5863b6"
        );
        assert_eq!(manifest.files[2].name, "vocab.txt");
        assert_eq!(manifest.files[2].bytes, 93_939);
        assert_eq!(
            manifest.files[2].sha256,
            "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d"
        );
    }
}
