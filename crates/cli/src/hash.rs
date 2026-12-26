//! The repo-hash used to namespace each project's remote directory.
//!
//! Deliberately not `std::hash`/`DefaultHasher`: those give no stability
//! guarantee across Rust releases, and the whole point of the repo-hash is that
//! it never moves for a given repo, on any machine, forever.

use atlas_common::crypto::sha256_hex;

/// The short deterministic project hash (`hash8`).
///
/// Input is the normalized origin URL (what atlas clones). For hashing only, it
/// is further canonicalized: lowercased, exactly one trailing `.git` stripped,
/// one trailing `/` stripped. Two spellings of the same repo therefore hash the
/// same, and a repo's dir never moves across installs.
pub(crate) fn repo_hash_of(normalized_url: &str) -> String {
    let mut s = normalized_url.to_lowercase();
    if let Some(stripped) = s.strip_suffix(".git") {
        s = stripped.to_string();
    }
    if s.ends_with('/') {
        s.pop();
    }
    sha256_hex(s.as_bytes())[..8].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_answer() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn hash8_of_abc() {
        // "abc" has no .git suffix or trailing slash, so canonicalization is a
        // no-op and hash8 is the first 8 hex chars of the standard vector.
        assert_eq!(&sha256_hex(b"abc")[..8], "ba7816bf");
    }

    #[test]
    fn empty_string_vector() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn repo_hash_canonicalizes() {
        // trailing .git and case do not change the hash
        assert_eq!(
            repo_hash_of("https://github.com/example-org/Sample-Frontend.git"),
            repo_hash_of("https://github.com/example-org/sample-frontend")
        );
    }
}
