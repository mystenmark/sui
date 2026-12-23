// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Fetched contents checked against their certified digest.

use messages::base::Digest;
use sui_types::messages_checkpoint::{FullCheckpointContents, VersionedFullCheckpointContents};
use synced::contents::{Invalid, verify};

/// A peer's contents: their bytes, their digest and the first user
/// signature's bytes.
fn fetched() -> (Vec<u8>, Digest, Vec<u8>) {
    let full = FullCheckpointContents::random_for_testing();
    let digest = Digest::new(full.checkpoint_contents().digest().into_inner());
    let signature = full.iter().next().unwrap().transaction.tx_signatures()[0]
        .as_ref()
        .to_vec();
    let bytes = bcs::to_bytes(&VersionedFullCheckpointContents::V1(full)).unwrap();
    (bytes, digest, signature)
}

#[test]
fn contents_matching_their_digest_verify() {
    let (bytes, digest, _) = fetched();
    let bump = messages::fast::Bump::default();
    assert!(verify(&bytes, &digest, &bump).is_ok());
}

/// The transaction digest does not cover its signatures, so a peer can
/// serve a certified transaction with signatures sui would not decode.
#[test]
fn a_transaction_signature_that_does_not_parse_is_malformed() {
    let (mut bytes, digest, signature) = fetched();
    // The transaction's copy comes before the contents' own list, which the
    // digest covers. Flagged as zkLogin, the Ed25519 bytes do not parse.
    let at = bytes
        .windows(signature.len())
        .position(|w| w == signature)
        .unwrap();
    bytes[at] = 5;
    let bump = messages::fast::Bump::default();
    assert_eq!(
        verify(&bytes, &digest, &bump).err(),
        Some(Invalid::Malformed)
    );
}
