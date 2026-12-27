//! Shared fixture for streaming upload unit and integration tests.
use atlas_common::crypto::{hex_encode, hmac_sha256, sha256_hex};
use atlas_common::s3::{ChunkSigContext, EMPTY_SHA256};

fn sign_chunk(ctx: &ChunkSigContext<'_>, prev_sig: &str, payload: &[u8]) -> String {
    let sts = format!(
        "AWS4-HMAC-SHA256-PAYLOAD\n{}\n{}\n{}\n{}\n{}",
        ctx.amz_date,
        ctx.scope_str,
        prev_sig,
        EMPTY_SHA256,
        sha256_hex(payload)
    );
    hex_encode(&hmac_sha256(ctx.signing_key, sts.as_bytes()))
}

pub(super) fn build_signed_aws_chunked(ctx: &ChunkSigContext<'_>, chunks: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut prev = ctx.seed_signature.to_ascii_lowercase();
    for c in chunks {
        let sig = sign_chunk(ctx, &prev, c);
        out.extend_from_slice(format!("{:x};chunk-signature={sig}\r\n", c.len()).as_bytes());
        out.extend_from_slice(c);
        out.extend_from_slice(b"\r\n");
        prev = sig;
    }
    let final_sig = sign_chunk(ctx, &prev, b"");
    out.extend_from_slice(format!("0;chunk-signature={final_sig}\r\n\r\n").as_bytes());
    out
}
