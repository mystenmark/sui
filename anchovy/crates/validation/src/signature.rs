// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! `GenericSignature` contents: what the reference's `Deserialize` checks,
//! which message parsing leaves to validation. A signature that fails here
//! makes the reference reject the whole transaction while deserializing.

use containers::Bump;
use fastcrypto::traits::ToFromBytes;
use messages::arena::BumpAlloc;
use messages::fast::Writer;
use messages::reader::Reader;
use messages::signature::{CompressedSignature, MultiSig, MultiSigPublicKey, PublicKey};

use crate::{Error, SuiErrorKind};

/// `MAX_SIGNER_IN_MULTISIG`.
const MAX_SIGNERS: usize = 10;
/// `MAX_BITMAP_VALUE`: one bit per possible signer.
const MAX_BITMAP: u16 = 0b11_1111_1111;
/// `MAX_VALIDATOR_COUNT`, which bounds a roaring bitmap's cardinality.
const MAX_ROARING_CARDINALITY: u64 = 150;

/// Flag, signature, key: the lengths of the single-key schemes.
const ED25519_SIGNATURE_LEN: usize = 1 + 64 + 32;
const SECP256_SIGNATURE_LEN: usize = 1 + 64 + 33;
pub(crate) const MLDSA65_SIGNATURE_LEN: usize = 1 + MLDSA65_SIG_LEN + MLDSA65_KEY_LEN;
pub(crate) const MLDSA65_SIG_LEN: usize = 3309;
pub(crate) const MLDSA65_KEY_LEN: usize = 1952;
pub(crate) const SECP384R1_SIGNATURE_LEN: usize = 1 + SECP384R1_SIG_LEN + SECP384R1_KEY_LEN;
pub(crate) const SECP384R1_SIG_LEN: usize = 96;
pub(crate) const SECP384R1_KEY_LEN: usize = 49;

#[derive(Clone, Copy, Debug)]
pub enum ParsedSignature<'a> {
    /// The signature is Ed25519, Secp256k1, Secp256r1, ML-DSA-65 or
    /// Secp384r1, encoded as `flag || signature || public key`.
    Simple(&'a [u8]),
    MultiSig(MultiSig<'a>),
    /// The pre-2023 multisig format, converted: keys decoded, the roaring
    /// bitmap reduced to the new format's `u16`.
    MultiSigLegacy {
        multisig: MultiSig<'a>,
        /// The reference's re-encoding (`GenericSignature::as_ref`): the
        /// bitmap rebuilt and the keys compressed, so it can differ from the
        /// wire bytes.
        canonical: &'a [u8],
    },
    /// Checked, but kept as bytes: the parsed inputs own heap strings, so
    /// verification parses them again.
    ZkLogin {
        bytes: &'a [u8],
        /// The reference's re-encoding, with field elements reduced and
        /// printed canonically, so it can differ from `bytes`.
        canonical: &'a [u8],
        /// The field holds the scheme flag of the ephemeral signature.
        ephemeral_flag: u8,
    },
    Passkey(Passkey<'a>),
}

/// A passkey (`WebAuthn`) assertion over a transaction: the authenticator signed
/// `authenticator_data || sha256(client_data_json)`, and the client data's
/// challenge is the transaction's signing digest.
#[derive(Clone, Copy, Debug)]
pub struct Passkey<'a> {
    pub authenticator_data: &'a [u8],
    pub client_data_json: &'a str,
    pub challenge: [u8; 32],
    /// A Secp256r1 signature, `r || s`, both in range.
    pub signature: &'a [u8; 64],
    /// A valid compressed Secp256r1 point.
    pub public_key: &'a [u8; 33],
}

impl ParsedSignature<'_> {
    /// The reference's `GenericSignature` variant.
    pub fn variant(&self) -> &'static str {
        match self {
            ParsedSignature::Simple(_) => "Signature",
            ParsedSignature::MultiSig(_) => "MultiSig",
            ParsedSignature::MultiSigLegacy { .. } => "MultiSigLegacy",
            ParsedSignature::ZkLogin { .. } => "ZkLoginAuthenticator",
            ParsedSignature::Passkey(_) => "PasskeyAuthenticator",
        }
    }
}

fn malformed(what: &str) -> Error {
    Error::new(SuiErrorKind::TransactionDeserializationError {
        error: what.to_owned(),
    })
}

/// `canonical` returns the bytes the reference serializes `bytes` as once it
/// decodes them into a `GenericSignature` (its `as_ref`), which checkpoint
/// contents hold. Only
/// zkLogin and legacy multisig signatures re-encode differently from the
/// wire; every other scheme keeps its bytes.
pub fn canonical<'a>(bytes: &'a [u8], bump: &'a Bump) -> Result<&'a [u8], Error> {
    if !matches!(bytes.first(), Some(3 | 5)) {
        return Ok(bytes);
    }
    Ok(match parse(bytes, bump)?.0 {
        ParsedSignature::MultiSigLegacy { canonical, .. }
        | ParsedSignature::ZkLogin { canonical, .. } => canonical,
        _ => bytes,
    })
}

/// Parses a `GenericSignature`, returning it with the length the reference
/// gives its re-serialization.
pub fn parse<'a>(bytes: &'a [u8], bump: &'a Bump) -> Result<(ParsedSignature<'a>, usize), Error> {
    let Some(&flag) = bytes.first() else {
        return Err(malformed("empty signature"));
    };
    let parsed = match flag {
        0 if bytes.len() == ED25519_SIGNATURE_LEN => ParsedSignature::Simple(bytes),
        1 | 2 if bytes.len() == SECP256_SIGNATURE_LEN => ParsedSignature::Simple(bytes),
        7 if bytes.len() == MLDSA65_SIGNATURE_LEN => ParsedSignature::Simple(bytes),
        // Neither the key nor the signature is checked until verification.
        9 if bytes.len() == SECP384R1_SIGNATURE_LEN => ParsedSignature::Simple(bytes),
        0..=2 | 7 | 9 => return Err(malformed("signature of the wrong length")),
        // The new format is tried first; anything it rejects is read as
        // the legacy one.
        3 => match multisig(&bytes[1..], bump) {
            Some(m) => ParsedSignature::MultiSig(m),
            None => legacy_multisig(&bytes[1..], bump)?,
        },
        5 => {
            let zk = zklogin(&bytes[1..]).ok_or_else(|| malformed("invalid zklogin"))?;
            ParsedSignature::ZkLogin {
                bytes,
                canonical: zklogin_canonical(&zk, bump)?,
                ephemeral_flag: zk.user_signature[0],
            }
        }
        6 => ParsedSignature::Passkey(
            passkey(&bytes[1..]).ok_or_else(|| malformed("invalid passkey"))?,
        ),
        _ => return Err(malformed("unknown signature scheme")),
    };
    let len = match parsed {
        ParsedSignature::MultiSigLegacy { canonical, .. }
        | ParsedSignature::ZkLogin { canonical, .. } => canonical.len(),
        _ => bytes.len(),
    };
    Ok((parsed, len))
}

/// `MultiSig::from_bytes`: the BCS body, then `init_and_validate`.
fn multisig<'a>(body: &'a [u8], bump: &'a Bump) -> Option<MultiSig<'a>> {
    let mut r = Reader::new(body);
    let m = MultiSig::parse(&mut r, &mut BumpAlloc(bump)).ok()?;
    r.finish().ok()?;
    let valid = !m.sigs.is_empty()
        && m.sigs.len() <= m.multisig_pk.pk_map.len()
        && m.bitmap <= MAX_BITMAP
        && multisig_pk_valid(&m.multisig_pk);
    valid.then_some(m)
}

/// `MultiSigPublicKey::validate`, in its order: the weight sum is taken only
/// once there are at most ten keys, so it fits a `u16`.
fn multisig_pk_valid(pk: &MultiSigPublicKey<'_>) -> bool {
    let map = pk.pk_map;
    pk.threshold != 0
        && !map.is_empty()
        && map.len() <= MAX_SIGNERS
        && map.iter().all(|(_, w)| *w != 0)
        && map.iter().map(|(_, w)| u16::from(*w)).sum::<u16>() >= pk.threshold
        && map
            .iter()
            .enumerate()
            .all(|(i, (k, _))| map[i + 1..].iter().all(|(other, _)| other != k))
}

/// A zkLogin authenticator, decoded with fastcrypto-zkp's own types so that
/// field elements and JWT details are accepted exactly as the reference
/// does.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct ZkLoginAuthenticator {
    pub inputs: fastcrypto_zkp::bn254::zk_login::ZkLoginInputs,
    pub max_epoch: u64,
    /// `flag || signature || key` of the ephemeral key.
    pub user_signature: Vec<u8>,
}

/// Decodes a zkLogin body (after the flag) as the reference does: BCS,
/// the ephemeral signature's length, then `ZkLoginInputs::init`.
pub(crate) fn zklogin(body: &[u8]) -> Option<ZkLoginAuthenticator> {
    let mut zk: ZkLoginAuthenticator = bcs::from_bytes(body).ok()?;
    let sig_len_ok = match zk.user_signature.first() {
        Some(0) => zk.user_signature.len() == ED25519_SIGNATURE_LEN,
        Some(1 | 2) => zk.user_signature.len() == SECP256_SIGNATURE_LEN,
        // Verification rejects these two as ephemeral keys.
        Some(7) => zk.user_signature.len() == MLDSA65_SIGNATURE_LEN,
        Some(9) => zk.user_signature.len() == SECP384R1_SIGNATURE_LEN,
        _ => false,
    };
    if !sig_len_ok {
        return None;
    }
    zk.inputs.init().ok()?;
    Some(zk)
}

/// `zklogin_canonical` writes the flag, then the BCS of `zk`, as
/// `ZkLoginAuthenticator::as_ref` does.
fn zklogin_canonical<'a>(zk: &ZkLoginAuthenticator, bump: &'a Bump) -> Result<&'a [u8], Error> {
    let bad = || malformed("invalid zklogin");
    let len = bcs::serialized_size(zk).map_err(|_| bad())?;
    let mut out = containers::Vec::with_capacity_in(1 + len, bump);
    out.push(5);
    out.resize(1 + len, 0);
    bcs::serialize_into(&mut &mut out[1..], zk).map_err(|_| bad())?;
    Ok(out.leak())
}

/// The fields of the client data the reference reads, with its serde
/// attributes (`passkey_types::webauthn::CollectedClientData`), so that the
/// same JSON is accepted.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
struct CollectedClientData {
    #[serde(rename = "type")]
    ty: ClientDataType,
    challenge: String,
    origin: String,
    #[serde(default)]
    cross_origin: Option<bool>,
    #[serde(flatten)]
    extra_data: (),
    #[serde(flatten)]
    unknown_keys: serde_json::Map<String, serde_json::Value>,
}

#[derive(serde::Deserialize, PartialEq)]
enum ClientDataType {
    #[serde(rename = "webauthn.create")]
    Create,
    #[serde(rename = "webauthn.get")]
    Get,
    #[serde(rename = "payment.get")]
    PaymentGet,
}

/// `PasskeyAuthenticator`'s deserialization: authenticator data, client
/// data JSON, and a Secp256r1 signature whose key and signature fastcrypto
/// accepts.
pub(crate) fn passkey(body: &[u8]) -> Option<Passkey<'_>> {
    let mut r = Reader::new(body);
    let authenticator_data = r.byte_vec().ok()?;
    let client_data_json = r.str().ok()?;
    let user_signature = r.byte_vec().ok()?;
    r.finish().ok()?;

    let client_data: CollectedClientData = serde_json::from_str(client_data_json).ok()?;
    if client_data.ty != ClientDataType::Get {
        return None;
    }
    let challenge = {
        use base64ct::Encoding as _;
        let mut buf = [0u8; 32];
        let decoded = base64ct::Base64UrlUnpadded::decode(&client_data.challenge, &mut buf).ok()?;
        if decoded.len() != 32 {
            return None;
        }
        buf
    };

    // `Signature::from_bytes`, which must be Secp256r1: flag, signature, key.
    if user_signature.len() != SECP256_SIGNATURE_LEN || user_signature[0] != 2 {
        return None;
    }
    let signature: &[u8; 64] = user_signature[1..65].try_into().ok()?;
    let public_key: &[u8; 33] = user_signature[65..].try_into().ok()?;
    fastcrypto::secp256r1::Secp256r1PublicKey::from_bytes(public_key).ok()?;
    fastcrypto::secp256r1::Secp256r1Signature::from_bytes(signature).ok()?;
    Some(Passkey {
        authenticator_data,
        client_data_json,
        challenge,
        signature,
        public_key,
    })
}

/// `MultiSigLegacy::from_bytes`: the same signatures, a roaring bitmap as
/// bytes, keys as base64 strings of `flag || key`, and a threshold.
fn legacy_multisig<'a>(body: &'a [u8], bump: &'a Bump) -> Result<ParsedSignature<'a>, Error> {
    let bad = || malformed("invalid multisig");
    let mut r = Reader::new(body);
    let sigs_start = r.pos();
    let n = r
        .seq_len(CompressedSignature::MIN_WIRE_SIZE)
        .map_err(|_| bad())?;
    let mut sigs = containers::Vec::with_capacity_in(n, bump);
    for _ in 0..n {
        sigs.push(CompressedSignature::parse(&mut r).map_err(|_| bad())?);
    }
    let sigs_wire = &body[sigs_start..r.pos()];
    let roaring_bytes = r.byte_vec().map_err(|_| bad())?;
    let n = r.seq_len(1 + 1).map_err(|_| bad())?;
    let mut pk_map = containers::Vec::with_capacity_in(n, bump);
    for _ in 0..n {
        let encoded = r.str().map_err(|_| bad())?;
        let weight = r.u8().map_err(|_| bad())?;
        let key = decode_legacy_key(encoded, bump).ok_or_else(bad)?;
        pk_map.push((key, weight));
    }
    let threshold = r.u16().map_err(|_| bad())?;
    r.finish().map_err(|_| bad())?;

    // `deserialize_sui_bitmap`: bounded cardinality, then rebuilt from its
    // values, which is what the reference serializes again.
    let bitmap = roaring::RoaringBitmap::deserialize_from(roaring_bytes).map_err(|_| bad())?;
    if bitmap.len() > MAX_ROARING_CARDINALITY {
        return Err(bad());
    }
    let canonical: roaring::RoaringBitmap = bitmap.iter().collect();
    // `bitmap_to_u16`.
    let mut bits = 0u16;
    for i in &canonical {
        if i >= 10 {
            return Err(bad());
        }
        bits |= 1 << i;
    }

    let multisig = MultiSig {
        sigs: sigs.leak(),
        bitmap: bits,
        multisig_pk: MultiSigPublicKey {
            pk_map: pk_map.leak(),
            threshold,
        },
    };
    if multisig.sigs.len() > multisig.multisig_pk.pk_map.len()
        || multisig.sigs.is_empty()
        || !multisig_pk_valid(&multisig.multisig_pk)
    {
        return Err(bad());
    }
    let canonical = legacy_multisig_canonical(sigs_wire, &canonical, &multisig.multisig_pk, bump);
    Ok(ParsedSignature::MultiSigLegacy {
        multisig,
        canonical,
    })
}

/// `legacy_multisig_canonical` writes what `MultiSigLegacy::as_ref` does:
/// the flag, the signatures as they came, the rebuilt bitmap, each key as
/// the base64 of its flag and compressed form, and the threshold.
fn legacy_multisig_canonical<'a>(
    sigs: &[u8],
    bitmap: &roaring::RoaringBitmap,
    pk: &MultiSigPublicKey<'_>,
    bump: &'a Bump,
) -> &'a [u8] {
    use base64ct::Encoding as _;
    let mut roaring_bytes = containers::Vec::with_capacity_in(bitmap.serialized_size(), bump);
    roaring_bytes.resize(bitmap.serialized_size(), 0);
    bitmap
        .serialize_into(&mut &mut roaring_bytes[..])
        .expect("the buffer has the bitmap's serialized size");

    let mut w = Writer::new_in(bump, 1 + sigs.len() + 5 + roaring_bytes.len() + 512);
    w.u8(3);
    w.raw(sigs);
    w.bytes(&roaring_bytes);
    w.len_prefix(pk.pk_map.len());
    for (key, weight) in pk.pk_map {
        let (flag, key) = legacy_key_parts(key);
        let mut decoded = [0u8; 1 + MLDSA65_KEY_LEN];
        decoded[0] = flag;
        decoded[1..=key.len()].copy_from_slice(key);
        let mut encoded = [0u8; LEGACY_KEY_BASE64_MAX];
        let encoded = base64ct::Base64::encode(&decoded[..=key.len()], &mut encoded)
            .expect("the buffer fits the longest key");
        w.str(encoded);
        w.u8(*weight);
    }
    w.u16(pk.threshold);
    w.finish_bytes()
}

/// The constant is the base64 length of the longest key and its flag.
const LEGACY_KEY_BASE64_MAX: usize = (1 + MLDSA65_KEY_LEN).div_ceil(3) * 4;

/// `legacy_key_parts` returns a legacy key's scheme flag and bytes, which
/// `PublicKey::encode_base64` concatenates.
fn legacy_key_parts<'k>(key: &PublicKey<'k>) -> (u8, &'k [u8]) {
    match *key {
        PublicKey::Ed25519(k) => (0, k),
        PublicKey::Secp256k1(k) => (1, k),
        PublicKey::Secp256r1(k) => (2, k),
        PublicKey::ZkLogin(_) => unreachable!("decoding rejects legacy zkLogin keys"),
        PublicKey::Passkey(k) => (6, k),
        PublicKey::MLDSA65(k) => (7, k),
        PublicKey::Secp384r1(k) => (9, k),
    }
}

/// `PublicKey::decode_base64`: a flag, then a key fastcrypto accepts. zkLogin
/// keys have no base64 form.
fn decode_legacy_key<'a>(encoded: &str, bump: &'a Bump) -> Option<PublicKey<'a>> {
    use base64ct::Encoding as _;
    // The longest key and its flag. A longer string fails here where the
    // reference fails on the key's length: both reject.
    let mut buf = [0u8; 1 + MLDSA65_KEY_LEN];
    let bytes = base64ct::Base64::decode(encoded, &mut buf).ok()?;
    let (&flag, key) = bytes.split_first()?;
    // The reference keeps the key as fastcrypto re-encodes it, which is
    // what the multisig's address hashes: a Secp256r1 key in SEC1's compact
    // form comes back compressed. A Secp384r1 key parses only compressed.
    let mut canonical = [0u8; 33];
    let key: &[u8] = match flag {
        0 => {
            let k = fastcrypto::ed25519::Ed25519PublicKey::from_bytes(key).ok()?;
            canonical[..32].copy_from_slice(k.as_bytes());
            &canonical[..32]
        }
        1 => {
            let k = fastcrypto::secp256k1::Secp256k1PublicKey::from_bytes(key).ok()?;
            canonical.copy_from_slice(k.as_bytes());
            &canonical
        }
        2 | 6 => {
            let k = fastcrypto::secp256r1::Secp256r1PublicKey::from_bytes(key).ok()?;
            canonical.copy_from_slice(k.as_bytes());
            &canonical
        }
        // Any key of the length parses, and encodes as given.
        7 if key.len() == MLDSA65_KEY_LEN => key,
        9 => {
            fastcrypto::secp384r1::Secp384r1PublicKey::from_bytes(key).ok()?;
            key
        }
        _ => return None,
    };
    let copy = |key: &[u8]| -> &'a [u8] {
        let mut v = containers::Vec::with_capacity_in(key.len(), bump);
        v.extend_from_slice(key);
        v.leak()
    };
    Some(match flag {
        0 => PublicKey::Ed25519(copy(key).try_into().ok()?),
        1 => PublicKey::Secp256k1(copy(key).try_into().ok()?),
        2 => PublicKey::Secp256r1(copy(key).try_into().ok()?),
        6 => PublicKey::Passkey(copy(key).try_into().ok()?),
        7 => PublicKey::MLDSA65(copy(key).try_into().ok()?),
        _ => PublicKey::Secp384r1(copy(key).try_into().ok()?),
    })
}

/// The length of `n` as a uleb128 prefix.
pub(crate) fn uleb_len(mut n: usize) -> usize {
    let mut len = 1;
    while n >= 0x80 {
        n >>= 7;
        len += 1;
    }
    len
}
