// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Fetched contents checked against their certified digest.

use messages::base::Digest;
use sui_types::messages_checkpoint::{FullCheckpointContents, VersionedFullCheckpointContents};
use synced::contents::{Invalid, verify};

/// `fetched` returns a peer's contents: their bytes, their digest, the
/// first user signature's bytes and its transaction data's BCS.
fn fetched() -> (Vec<u8>, Digest, Vec<u8>, Vec<u8>) {
    let full = FullCheckpointContents::random_for_testing();
    let digest = Digest::new(full.checkpoint_contents().digest().into_inner());
    let transaction = &full.iter().next().unwrap().transaction;
    let signature = transaction.tx_signatures()[0].as_ref().to_vec();
    let data = bcs::to_bytes(transaction.data().transaction_data()).unwrap();
    let bytes = bcs::to_bytes(&VersionedFullCheckpointContents::V1(full)).unwrap();
    (bytes, digest, signature, data)
}

fn position(bytes: &[u8], part: &[u8]) -> usize {
    bytes.windows(part.len()).position(|w| w == part).unwrap()
}

fn malformed(bytes: &[u8], digest: &Digest) {
    let bump = messages::fast::Bump::default();
    assert_eq!(verify(bytes, digest, &bump).err(), Some(Invalid::Malformed));
}

#[test]
fn contents_matching_their_digest_verify() {
    let (bytes, digest, _, _) = fetched();
    let bump = messages::fast::Bump::default();
    assert!(verify(&bytes, &digest, &bump).is_ok());
}

/// The transaction digest does not cover its signatures, so a peer can
/// serve a certified transaction with signatures sui would not decode.
#[test]
fn a_transaction_signature_that_does_not_parse_is_malformed() {
    let (bytes, digest, signature, _) = fetched();
    // The transaction's copy comes before the contents' own list, which the
    // digest covers. Flagged as zkLogin or as an unknown scheme, the Ed25519
    // bytes do not parse.
    let at = position(&bytes, &signature);
    for flag in [4, 5] {
        let mut bytes = bytes.clone();
        bytes[at] = flag;
        malformed(&bytes, &digest);
    }
}

/// Nor does the transaction digest cover the intent, which sui requires to
/// be a transaction's.
#[test]
fn a_transaction_with_another_intent_is_malformed() {
    let (mut bytes, digest, _, data) = fetched();
    // The intent's scope, version and app id precede the transaction data.
    let at = position(&bytes, &data) - 3;
    assert_eq!(bytes[at..at + 3], [0, 0, 0]);
    bytes[at] = 1;
    malformed(&bytes, &digest);
}
