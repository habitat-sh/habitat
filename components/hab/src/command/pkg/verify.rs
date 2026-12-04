use crate::{common::ui::{Status,
                         UI,
                         UIWriter},
            error::Result};
use habitat_core::{crypto::{artifact,
                            keys::KeyCache},
                   package::PackageArchive};
use std::path::Path;

pub fn start(ui: &mut UI, src: &Path, key_cache: &KeyCache) -> Result<()> {
    ui.begin(format!("Verifying artifact {}", src.display()))?;
    let signer = artifact::artifact_signer(src)?;
    let (name_with_rev, hash) = artifact::verify(src, key_cache, signer.name())?;
    let origin = PackageArchive::new(src)?.ident()?.origin;
    artifact::validate_signer_origin(&name_with_rev, &origin)?;
    ui.status(Status::Verified,
              format!("checksum {} signed with {}", hash, name_with_rev))?;
    ui.end(format!("Verified artifact {}.", src.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::{self,
                   File},
              io};

    #[test]
    fn verifies_signature_before_reading_package_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let cache = KeyCache::new(dir.path().join("keys"));
        cache.setup().unwrap();
        let (_, secret) = cache.new_signing_pair(&"acme".parse().unwrap()).unwrap();
        let payload = dir.path().join("not-an-archive");
        fs::write(&payload, b"not compressed").unwrap();
        let signed = dir.path().join("invalid.hart");
        artifact::sign(&payload, &signed, &secret).unwrap();
        let mut bytes = fs::read(&signed).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&signed, bytes).unwrap();

        let error = start(&mut UI::with_sinks(), &signed, &cache).unwrap_err();
        assert!(error.to_string().contains("Habitat artifact is invalid"),
                "{error}");
    }

    #[test]
    fn verified_signer_must_match_package_origin() {
        let dir = tempfile::tempdir().unwrap();
        let cache = KeyCache::new(dir.path().join("keys"));
        cache.setup().unwrap();
        let (_, acme_key) = cache.new_signing_pair(&"acme".parse().unwrap()).unwrap();
        let (_, happy_key) = cache.new_signing_pair(&"happyhumans".parse().unwrap())
                                  .unwrap();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
                                                 .join("core")
                                                 .join("tests")
                                                 .join("fixtures")
                                                 .join("happyhumans-possums-8.1.\
                                                        4-20160427165340-x86_64-linux.hart");
        let payload = dir.path().join("payload.tar.xz");
        io::copy(&mut artifact::get_archive_reader(fixture).unwrap(),
                 &mut File::create(&payload).unwrap()).unwrap();
        let signed = dir.path().join("package.hart");

        artifact::sign(&payload, &signed, &acme_key).unwrap();
        let error = start(&mut UI::with_sinks(), &signed, &cache).unwrap_err();
        assert!(error.to_string().contains("does not match package origin"));

        artifact::sign(&payload, &signed, &happy_key).unwrap();
        assert!(start(&mut UI::with_sinks(), &signed, &cache).is_ok());
    }
}
