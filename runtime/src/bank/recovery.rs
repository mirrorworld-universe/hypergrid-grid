use {
    super::{partitioned_epoch_rewards::EpochRewardStatus, Bank},
    solana_account::{AccountSharedData, ReadableAccount},
    solana_pubkey::Pubkey,
    solana_sha256_hasher::hashv,
    std::sync::Arc,
};

impl Bank {
    /// Build a synthetic checkpoint for the offline ledger-tool recovery rehearsal.
    /// It must be distributed as a snapshot, not replayed from shreds of the old fork.
    pub fn new_for_validator_recovery(
        parent: Arc<Self>,
        identity: &Pubkey,
        changes: [(&Pubkey, &AccountSharedData); 2],
    ) -> Result<Self, &'static str> {
        if !parent.is_frozen() || !parent.is_complete() {
            return Err("recovery requires a complete, frozen source bank");
        }
        if !matches!(&parent.epoch_reward_status, EpochRewardStatus::Inactive) {
            return Err("cannot recover during epoch rewards distribution");
        }

        let slot = parent
            .slot()
            .checked_add(1)
            .ok_or("recovery slot overflow")?;
        let epoch = parent.epoch();
        let next_epoch = epoch.checked_add(1).ok_or("recovery epoch overflow")?;
        if parent.epoch_schedule().get_epoch(slot) != epoch
            || parent.epoch_schedule().get_leader_schedule_epoch(slot) != next_epoch
        {
            return Err("recovery requires a same-epoch child with a one-epoch lookahead");
        }
        if parent.hard_forks().iter().any(|(fork, _)| *fork >= slot)
            || parent
                .epoch_stakes
                .keys()
                .any(|cached| *cached > next_epoch)
        {
            return Err("source bank already has a future hard fork or leader schedule");
        }

        let capitalization = parent.capitalization();
        parent.register_hard_fork(slot);
        let mut bank = Self::new_from_parent(parent, identity, slot);
        bank.store_accounts((slot, changes.as_slice()));

        // The current epoch also caches vote authorities. Replacing only the next
        // epoch would still let the compromised key sign votes on the restart fork.
        for epoch in [epoch, next_epoch] {
            bank.epoch_stakes.remove(&epoch);
            bank.update_epoch_stakes(epoch);
        }

        // Test ticks use Hash::new_unique(), which would make separate rehearsals
        // depend on process state. Bind the synthetic blockhash to this recovery.
        let [(first_key, first_account), (second_key, second_account)] = changes;
        let mut tick = hashv(&[
            b"sonic-validator-recovery-v1",
            bank.parent_hash.as_ref(),
            first_key.as_ref(),
            first_account.data(),
            second_key.as_ref(),
            second_account.data(),
        ]);
        for _ in 0..bank.ticks_per_slot() {
            tick = hashv(&[tick.as_ref()]);
            bank.register_tick_for_test(&tick);
        }
        if !bank.is_complete() {
            return Err("synthetic recovery bank did not reach its last tick");
        }
        bank.freeze();
        if bank.capitalization() != capitalization {
            return Err("recovery changed capitalization");
        }
        Ok(bank)
    }
}
