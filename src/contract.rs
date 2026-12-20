//! 运行时契约门面：纯契约类型与校验来自 `xxt_core::contract`。
//!
//! artifact 的存在性、文件类型与 sha256 需要读本机文件系统，这部分由这里的
//! `FsArtifactProbe` 实现 `xxt_core::contract::answer_set::ArtifactProbe` 注入；
//! `xxt_core` 自身不引入 `std::fs`。

pub use xxt_core::contract::*;

pub mod answer_set {
    use std::io::Read;
    use std::path::Path;

    use sha2::{Digest, Sha256};

    pub use xxt_core::contract::answer_set::*;

    use xxt_core::contract::question_set::QuestionSet;

    struct FsArtifactProbe;

    impl ArtifactProbe for FsArtifactProbe {
        fn metadata(&self, path: &Path) -> Result<ArtifactMetadata, ProbeError> {
            let metadata = std::fs::symlink_metadata(path).map_err(|err| {
                if err.kind() == std::io::ErrorKind::NotFound {
                    ProbeError::NotFound
                } else {
                    ProbeError::Io(err.to_string())
                }
            })?;
            Ok(ArtifactMetadata {
                bytes: metadata.len(),
                is_symlink: metadata.file_type().is_symlink(),
                is_file: metadata.is_file(),
            })
        }

        fn sha256(&self, path: &Path) -> Result<String, ProbeError> {
            sha256_file(path).map_err(|err| ProbeError::Read(err.to_string()))
        }
    }

    fn sha256_file(path: &Path) -> std::io::Result<String> {
        let mut file = std::fs::File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest.as_slice() {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
        }
        Ok(hex)
    }

    pub fn validate_static(set: &AnswerSet) -> Result<Validated, Vec<FieldError>> {
        xxt_core::contract::answer_set::validate_static_with(set, &FsArtifactProbe)
    }

    pub fn validate_against(
        set: &AnswerSet,
        qs: &QuestionSet,
        allow_partial: bool,
    ) -> Result<Validated, Vec<FieldError>> {
        xxt_core::contract::answer_set::validate_against_with(
            set,
            qs,
            allow_partial,
            &FsArtifactProbe,
        )
    }
}
