# Phase 31: the weekly rebase, onto sui main of 2026-12-18

PR #31 (phase 30) merged as 54de857712. `anchovy-main` is rebased onto sui
main of 2026-12-18 (140 upstream commits, no conflicts); protocol snapshots
up to 142 are unchanged, so the versions anchovy runs mean what they did.

## Done
- fastcrypto at sui's revision: zkLogin V1 verifies V1 proofs only, and the
  circuit mode is gone (#28969).
- Execution v4 leaves the new type instantiation charge off; consensus takes
  the post-quantum TLS settings and an authority's (unset) post-quantum key
  (#28800); a fullnode's plaintext RPC address is `fullnode_http_address`.
- `SharedTransactionDenyConfig` V2 (denied signature schemes, #28867): it
  parses, votes reject it until `share_transaction_deny_config_v2`
  (protocol 148), and its share limits count the schemes.
- The oracle passes the input checks their epoch and writes V2 deny-config
  cases; the vectors are regenerated, and validation and decoding match.
- The minimal test genesis takes its protocol version's framework snapshot,
  as sui's genesis builder does (`sui-framework-snapshot`, approved): sui
  main's built-in framework has `0x2::mldsa`, whose native only execution
  v5 has.
- Validator TLS on sui-tls's provider: aws-lc-rs, X25519MLKEM768 then X25519.
- Rebase follow-ups from the final review: anemo, tidehunter and the gRPC/TLS
  lock versions at sui's; frozen address withdrawals rejected as sui's while
  coin regulation is off; secp384r1 decoded, then rejected with sui's errors
  and invalidating blocks while `secp384r1_auth` is off, with oracle vectors.
- derp updated to 0.1.1 (main 06f1991). Sweep: seeds 1-24 of every compat
  test but the ignored upgrade test (792 runs), one failure, below; after its
  fix, seeds 1-48 of that test pass.
- P2p: `send_signatures` and `push_signatures` no longer hold the epoch
  handle (and so the store) across their awaits on the collector.
- Checkpoint contents hold user signatures as sui re-encodes them: zkLogin
  (field elements printed canonically) and legacy multisig (bitmap rebuilt,
  keys compressed). Contents built from wire bytes forked from sui's. The
  legacy multisig size counts keys compressed, as sui does, so votes near
  the size limits match. Oracle vectors record the re-encoding.

## Found
- `the_network_upgrades_with_anchovy_s_support` crashed: any upgrade publishes
  sui's built-in framework, which execution v4 cannot run, so no network
  upgrades to a v4 protocol version on sui main, in the reference either. The
  test is ignored until execution v5.
- derp seed 10 of `anchovy_resumes_alike_after_a_crash`: an anemo handler
  (`send_signatures`, found with crabby by watching the store's count) still
  held the stopped epoch's handle when the restart checked that the node held
  the store alone. The restart now waits, bounded, for such tasks.

## Remaining
- State sync fetch: contents whose signatures re-encode to the certified
  digest are rejected (sui decodes and re-encodes them first). Honest peers
  serve the certified bytes, so only a byzantine peer is refused.
- Execution v5 (protocol 143 on): needed to follow sui past 142, and to run
  the upgrade test again.
- Next phase, first: checkpoint contents list the signatures of the stored
  copy of each transaction, which is a state-sync peer's copy when the synced
  path executed it first; sui lists the consensus copy. A byzantine peer can
  swap in another well-formed signature and make a lagging anchovy fork-panic.
  Carry the consensus copy's signatures (through the alias claim) with the
  executed effects instead.
- Next phase: votes do not verify `CheckpointSignatureV2` (epoch, membership,
  BLS) as sui's `batch_verify_checkpoints` does, so a byzantine proposer's
  bad checkpoint signature is accepted by anchovy and rejected by sui.
- `reject_mldsa65_in_legacy_multisig`: not implemented; reachable only once
  `mldsa65_auth` is on (145).
- Not ported, reachable only past 142: `secp256r1_strict_public_keys` (146,
  #28652: compact r1 keys rejected), `strict_multisig_signature_count` (148,
  #28942), `gasless_max_signatures_size_bytes` (148, #28859: signatures and
  data limited separately), frozen address withdrawals with coin regulation on
  (146, SeizeAuth checks).
- Measure the checkpoint builder's zkLogin re-parse (one parse per zkLogin
  signature per checkpoint) under a zkLogin-heavy load; keep the canonical
  bytes from validation if it matters.
- The consensus transaction pool: not planned yet.
- Post-quantum TLS for consensus: anchovy passes `tls_pq_auth` and
  `tls_pq_auth_only` but has no post-quantum network key. No version anchovy
  runs enables them.
- `tools/validator-client` builds against sui main again, but it runs the
  removed `anchovy-validator` binary; it needs porting to `anchovy-node`.
