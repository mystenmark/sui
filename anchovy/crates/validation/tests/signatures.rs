// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Signature parsing and re-encoding against the reference's
//! `GenericSignature::from_bytes` and `as_ref`, from
//! `sui-oracle --signature-vectors`.

use containers::Bump;

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn matches_the_reference() {
    let mut mismatches = vec![];
    let mut count = 0;
    for line in include_str!("data/signatures.vectors").lines() {
        let fields = line.split(' ').collect::<Vec<_>>();
        let (label, hex, verdict, reencoded) = match fields[..] {
            [label, hex, verdict] => (label, hex, verdict, None),
            [label, hex, verdict, reencoded] => (label, hex, verdict, Some(unhex(reencoded))),
            _ => panic!("bad line {line}"),
        };
        let bytes = unhex(hex);
        let bump = Bump::with_capacity(4096);
        let ours = match validation::signature::parse(&bytes, &bump) {
            Ok((parsed, len)) => format!("{}:{len}", parsed.variant()),
            Err(_) => "error".to_owned(),
        };
        if ours != verdict {
            mismatches.push(format!("{label}: reference {verdict}, ours {ours}"));
        }
        // What checkpoint contents hold: the reference's re-encoding, which
        // the vector gives when it differs from the input.
        if verdict != "error" {
            let expected = reencoded.as_deref().unwrap_or(&bytes);
            match validation::signature::canonical(&bytes, &bump) {
                Ok(ours) if ours == expected => {}
                Ok(_) => mismatches.push(format!("{label}: re-encoded differently")),
                Err(e) => mismatches.push(format!("{label}: not re-encoded: {e:?}")),
            }
        }
        count += 1;
    }
    assert!(count > 0);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
