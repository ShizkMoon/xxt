use super::*;

struct NoBlobResolver;

impl ArtifactResolver for NoBlobResolver {
    fn resolve(&self, _: &ArtifactSource) -> Result<ArtifactContent, ArtifactResolveError> {
        Err(ArtifactResolveError::Invalid(
            "blob artifact requires a CAS resolver",
        ))
    }
}

struct PreviewResolver(String);

impl ArtifactResolver for PreviewResolver {
    fn resolve(&self, _: &ArtifactSource) -> Result<ArtifactContent, ArtifactResolveError> {
        Err(ArtifactResolveError::Missing)
    }

    fn accepts_declared_blob(&self, sha256: &str) -> bool {
        sha256 == self.0
    }
}

#[test]
fn parse_artifact_source_matches_contract_path_rules() {
    let p = parse_artifact_source;
    let sha = "A".repeat(64);
    let blob = p(&format!("blob:{sha}")).unwrap();
    assert_eq!(blob, ArtifactSource::Blob(sha.to_ascii_lowercase()));
    for raw in ["/tmp/a.png", "C:\\a.png", "c:/a.png"] {
        assert!(matches!(p(raw), Ok(ArtifactSource::Local(_))), "{raw}");
    }
    for raw in ["\\\\server\\share\\a.png", "dir\\a.png", "\\a.png"] {
        assert_eq!(p(raw).unwrap_err(), ArtifactPathError::Relative, "{raw}");
    }
    let upper_blob = format!("BLOB:{sha}");
    for raw in ["C:foo", upper_blob.as_str(), "file:///a.png"] {
        let err = p(raw).unwrap_err();
        assert_eq!(err, ArtifactPathError::UnsupportedScheme, "{raw}");
    }
    for raw in [
        "blob:xyz".to_string(),
        format!("blob:{}", "a".repeat(63)),
        format!("blob:{}", "a".repeat(65)),
    ] {
        let err = p(&raw).unwrap_err();
        assert_eq!(err, ArtifactPathError::InvalidBlobDigest, "{raw}");
    }
}

#[test]
fn declared_blob_preview_skips_bytes_but_enforces_metadata() {
    let sha = "a".repeat(64);
    let resolver = PreviewResolver(sha.clone());
    let artifact = Artifact {
        kind: ArtifactKind::Image,
        path: format!("blob:{sha}"),
        filename: Some("preview.png".to_string()),
        mime: "image/png".to_string(),
        sha256: Some(sha.to_ascii_uppercase()),
    };
    let validated = validate_artifact_with("q1", &artifact, &resolver).unwrap();
    assert_eq!(validated.bytes, 0);
    assert_eq!(validated.sha256, sha);
    assert_eq!(validated.filename, "preview.png");

    let err = validate_artifact_with("q1", &artifact, &NoBlobResolver).unwrap_err();
    assert!(
        err.to_string()
            .contains("blob artifact requires a CAS resolver"),
        "{err}"
    );

    let other = PreviewResolver("b".repeat(64));
    let err = validate_artifact_with("q1", &artifact, &other).unwrap_err();
    assert!(
        matches!(err, AnswerError::ArtifactMissing { .. }),
        "{err:?}"
    );

    let check_err = |bad: &Artifact, text: &str| {
        let err = validate_artifact_with("q1", bad, &resolver).unwrap_err();
        assert!(err.to_string().contains(text), "{err}");
    };
    let mut bad = artifact.clone();
    bad.filename = None;
    check_err(&bad, "artifact filename is missing");
    bad = artifact.clone();
    bad.sha256 = Some("c".repeat(64));
    check_err(&bad, "sha256 does not match file contents");
    bad = artifact.clone();
    bad.kind = ArtifactKind::File;
    check_err(&bad, "artifact extension conflicts with file kind");
}
