use sha2::{Digest, Sha256};
use std::path::Path;

/// Client builds this crate was tested with. Each line is a library, its SHA-256 as shipped
/// and its SHA-256 after `strip --strip-debug`.
const TESTED: [(&str, &str); 2] = [
    ("Tibero 7 Docker Hub bundle", include_str!("../checksums/tibero7-docker-hub.sha256")),
    ("Tibero 7 FS02_PS05 build 324127", include_str!("../checksums/tibero7-fs02_ps05-324127.sha256")),
];

/// Name of the tested client build in `directory`, or `None` for any other build.
///
/// All libraries must belong to the same build. An unknown build is not wrong, only untested.
pub fn identify(directory: &Path) -> std::io::Result<Option<&'static str>> {
    for (name, build) in TESTED {
        if matches(directory, build)? {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

fn matches(directory: &Path, build: &str) -> std::io::Result<bool> {
    for line in build.lines() {
        let mut fields = line.split_whitespace();
        let file = directory.join(fields.next().unwrap_or_default());
        let digest = match std::fs::read(&file) {
            Ok(bytes) => Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if !fields.any(|expected| expected == digest) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_lists_are_complete_and_other_files_are_not_recognised() {
        for (_, build) in TESTED {
            assert_eq!(build.lines().count(), 11);
            for line in build.lines() {
                let fields: Vec<_> = line.split_whitespace().collect();
                assert_eq!(fields.len(), 3);
                assert!(fields[1..].iter().all(|hash| hash.len() == 64));
            }
        }
        let directory = std::env::temp_dir().join(format!("tibero-checksums-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        assert_eq!(identify(&directory).unwrap(), None);
        for line in TESTED[0].1.lines() {
            std::fs::write(directory.join(line.split_whitespace().next().unwrap()), b"altered").unwrap();
        }
        assert_eq!(identify(&directory).unwrap(), None);
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
