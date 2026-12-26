//! Read-only snapshots for applications that need a digest, never file contents.
use super::{HostGrant, NativeApplicationOptions};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
};

const MAX_BYTES: u64 = 1 << 30;
const MAX_INPUTS: usize = mncs_model::HOST_READ_PAGE_BYTES / 32;

fn digest(input: &mut impl Read, limit: u64) -> Result<[u8; 32], String> {
    let mut hash = Sha256::new();
    let count = io::copy(&mut input.take(limit + 1), &mut hash).map_err(|e| e.to_string())?;
    if count > limit {
        return Err(format!("input exceeds {limit} bytes"));
    }
    Ok(hash.finalize().into())
}

pub(super) fn load(
    options: &NativeApplicationOptions,
    stdin: &mut impl Read,
) -> Result<Vec<HostGrant>, String> {
    let inputs = &options.digest_grants;
    if inputs.len() > MAX_INPUTS || inputs.iter().filter(|(_, path)| path == "-").count() > 1 {
        return Err(format!(
            "expected at most {MAX_INPUTS} inputs and one stdin"
        ));
    }
    let mut groups = BTreeMap::<String, Vec<u8>>::new();
    for (capability, path) in inputs {
        if options
            .read_grants
            .iter()
            .chain(&options.page_grants)
            .chain(&options.process_grants)
            .chain(&options.fs_grants)
            .chain(&options.provider_grants)
            .any(|(name, _)| name == capability)
            || options.structured_grants.contains(capability)
            || options.time_grants.contains(capability)
        {
            return Err(format!("conflicting grant for {capability:?}"));
        }
        let bytes = if path == "-" {
            digest(stdin, MAX_BYTES)?
        } else {
            let metadata = std::fs::metadata(path).map_err(|e| format!("{path:?}: {e}"))?;
            if !metadata.is_file() || metadata.len() > MAX_BYTES {
                return Err(format!(
                    "expected a regular file of at most {MAX_BYTES} bytes: {path:?}"
                ));
            }
            let mut file = File::open(path).map_err(|e| format!("{path:?}: {e}"))?;
            if !file.metadata().map_err(|e| e.to_string())?.is_file() {
                return Err("file changed before opening".into());
            }
            digest(&mut file, MAX_BYTES)?
        };
        groups
            .entry(capability.clone())
            .or_default()
            .extend_from_slice(&bytes);
    }
    Ok(groups
        .into_iter()
        .map(|(capability, bytes)| HostGrant {
            capability,
            locator: "sha256-inputs".into(),
            bytes,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn inputs(paths: &[&str]) -> NativeApplicationOptions {
        NativeApplicationOptions {
            digest_grants: paths
                .iter()
                .map(|path| ("hash".into(), path.to_string()))
                .collect(),
            ..Default::default()
        }
    }
    #[test]
    fn ordered_raw_digests_and_fresh_stdin() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        let options = inputs(&[path, "-", path]);
        let grant = load(&options, &mut &b"abc"[..]).unwrap().remove(0);
        assert_eq!(grant.bytes.len(), 96);
        assert_eq!(&grant.bytes[..32], &grant.bytes[64..]);
        assert_eq!(&grant.bytes[32..64], &Sha256::digest(b"abc")[..]);
        assert_ne!(
            grant.bytes,
            load(&options, &mut io::empty()).unwrap()[0].bytes
        );
        assert_ne!(
            super::super::native_grant_identity(&options),
            super::super::native_grant_identity(&inputs(&["-", path, path]))
        );
    }
    #[test]
    fn refuse_overflow_ambiguous_input_and_nonfiles() {
        assert!(digest(&mut &b"abc"[..], 2).is_err());
        assert!(digest(&mut &b"abc"[..], 3).is_ok());
        assert!(load(&inputs(&["-", "-"]), &mut io::empty()).is_err());
        assert!(load(&inputs(&["."]), &mut io::empty()).is_err());
        assert!(load(&inputs(&["missing-file"; MAX_INPUTS + 1]), &mut io::empty()).is_err());
        let mut options = inputs(&["-"]);
        options.structured_grants.push("hash".into());
        assert!(load(&options, &mut io::empty()).is_err());
    }
}
