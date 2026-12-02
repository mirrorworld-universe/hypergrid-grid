---
title: Sole-validator recovery rehearsal
---

Use this offline mode only for a coordinated recovery rehearsal on a **disposable ledger copy**. It creates a full snapshot of a synthetic hard-fork checkpoint. It does not submit transactions, start a validator, or make the output an approved production fork. Keep the original ledger and tower intact.

## Prepare the input

Agree on a source bank with the other operators. Compare the bank hash from independent ledgers; the `getBlock` blockhash is not the bank hash. The input copy must end at that exact slot, with the shreds and snapshots needed to verify it. Use private copies of all ledger, accounts, and snapshot files. Do not hardlink files or point the tool at a running node's data.

```sh
agave-ledger-tool -l "$REHEARSAL_LEDGER" verify \
  --halt-at-slot "$SOURCE_SLOT" --print-bank-hash
```

Prepare `recovery.json` with public keys only. Replace the sample slot and all placeholders with independently verified values. The new identity must already be a funded system account in the source bank. Do not import any keys from the suspect host.

```json
{
  "genesis_hash": "GENESIS_HASH",
  "source_slot": 142610801,
  "source_bank_hash": "AGREED_BANK_HASH",
  "old_identity": "COMPROMISED_IDENTITY_PUBKEY",
  "new_identity": "CLEAN_IDENTITY_PUBKEY",
  "vote_account": "EXISTING_VOTE_ACCOUNT_PUBKEY",
  "vote_withdrawer": "EXISTING_CLEAN_VOTE_WITHDRAWER_PUBKEY",
  "stake_account": "EXISTING_STAKE_ACCOUNT_PUBKEY",
  "new_staker": "CLEAN_STAKER_PUBKEY",
  "new_stake_withdrawer": "CLEAN_STAKE_WITHDRAWER_PUBKEY"
}
```

## Create and verify the snapshot

```sh
mkdir "$REHEARSAL_OUTPUT"
agave-ledger-tool -l "$REHEARSAL_LEDGER" create-snapshot \
  "$SOURCE_SLOT" "$REHEARSAL_OUTPUT" --validator-recovery-rehearsal recovery.json
```

The tool refuses a different source bank, a nonempty or overlapping output path, and combinations with other state edits. It requires the targeted vote account to be the sole vote account with active stake and the targeted stake account to account for that effective weight. It keeps both account addresses, balances, vote credits and lockouts. It keeps the verified vote withdrawer, makes the new identity the sole authorized voter, and rotates both stake authorities. The existing delegation keeps exactly its source effective weight, no longer cooling down. This does not recover funds already withdrawn. The tool rejects capitalization changes.

The checkpoint is at `SOURCE_SLOT + 1`; the first live slot is `SOURCE_SLOT + 2`. The tool does not advance the epoch. Instead it rebuilds current and next epoch stakes and verifies the new leader and voter before writing an archive. It refuses to create the checkpoint across an epoch boundary or during epoch rewards distribution. The synthetic checkpoint cannot be replayed from the old fork's shreds.

1. Run the same plan on a second disposable copy. Compare the emitted checkpoint slot, bank hash, snapshot hash in the archive name, and shred version. Check the original and new capitalization and both balances. Publish the chosen archive's SHA-256 digest alongside the verified fork identifiers.
2. Verify that digest before restoring the archive with an unmodified validator on an isolated network with no mainnet entrypoints or ingress. Use fresh rehearsal directories. Verify the expected bank hash and shred version from the tool output. Do not add a separate `--hard-fork` for the synthetic checkpoint; the snapshot already contains it.
3. Check both accounts, the first scheduled leader, successful votes, advancing finalized slots, and a normal transfer on the rehearsal network. Inspect the new identity's vote-fee runway. Confirm a second clean peer loads and follows the exact same fork. Do not reuse the old tower for a different identity or copy a rehearsal tower back to production.
4. Stop at rehearsal. A production decision requires separate agreement on the source bank, fork artifact, clean validator keys, and RPC/peer cutover. See [Restarting a Solana Cluster](restart-cluster.md) for coordination guidance.
