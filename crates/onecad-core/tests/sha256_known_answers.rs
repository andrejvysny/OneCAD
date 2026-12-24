//! Container digests, import keys and history hashes are SHA-256 on every host, but
//! the compression code differs: ARMv8 instructions on Apple silicon, SHA-NI or
//! portable code on x86. Each backend must give the published FIPS 180 answers.
use sha2::{Digest, Sha256};

const MILLION_A: &str = "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0";

fn hex(digest: impl AsRef<[u8]>) -> String {
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn published_messages_have_their_published_digests() {
    let long_message = [b'a'; 1_000_000];
    let answers: [(&[u8], &str); 5] = [
        (
            b"",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        ),
        (
            b"abc",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        // The padding does not fit the first block.
        (
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
        ),
        (
            b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmn\
              hijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu",
            "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1",
        ),
        // 15,625 blocks in one call.
        (&long_message, MILLION_A),
    ];
    for (message, digest) in answers {
        assert_eq!(
            hex(Sha256::digest(message)),
            digest,
            "{} bytes",
            message.len()
        );
    }
}

/// Archive writers and record hashers feed pieces of any length.
#[test]
fn piecewise_input_gives_the_same_digest() {
    let message = [b'a'; 1_000_000];
    for piece in [1, 63, 64, 65, 4_099] {
        let mut hasher = Sha256::new();
        message.chunks(piece).for_each(|part| hasher.update(part));
        assert_eq!(hex(hasher.finalize()), MILLION_A, "pieces of {piece}");
    }
}
