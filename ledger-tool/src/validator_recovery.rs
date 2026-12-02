use {
    serde::{de::Error as _, Deserialize, Deserializer},
    solana_account::{state_traits::StateMut, AccountSharedData, ReadableAccount, WritableAccount},
    solana_clock::{Epoch, Slot},
    solana_hash::Hash,
    solana_ledger::leader_schedule_utils::slot_leader_at,
    solana_pubkey::Pubkey,
    solana_runtime::bank::Bank,
    solana_shred_version::compute_shred_version,
    solana_stake_interface::{program as stake_program, state::StakeStateV2},
    solana_system_interface::program as system_program,
    solana_vote_program::vote_state::{
        self, VoteInit, VoteState, VoteState1_14_11, VoteStateVersions,
    },
    std::{
        fmt,
        fs::{self, File},
        path::Path,
        str::FromStr,
        sync::Arc,
    },
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecoveryPlan {
    #[serde(deserialize_with = "from_string")]
    genesis_hash: Hash,
    pub(crate) source_slot: Slot,
    #[serde(deserialize_with = "from_string")]
    source_bank_hash: Hash,
    #[serde(deserialize_with = "from_string")]
    old_identity: Pubkey,
    #[serde(deserialize_with = "from_string")]
    new_identity: Pubkey,
    #[serde(deserialize_with = "from_string")]
    vote_account: Pubkey,
    #[serde(deserialize_with = "from_string")]
    vote_withdrawer: Pubkey,
    #[serde(deserialize_with = "from_string")]
    new_vote_withdrawer: Pubkey,
    #[serde(deserialize_with = "from_string")]
    stake_account: Pubkey,
    #[serde(deserialize_with = "from_string")]
    new_staker: Pubkey,
    #[serde(deserialize_with = "from_string")]
    new_stake_withdrawer: Pubkey,
}

fn from_string<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: FromStr,
    T::Err: fmt::Display,
{
    String::deserialize(deserializer)?
        .parse()
        .map_err(D::Error::custom)
}

impl RecoveryPlan {
    pub(crate) fn load(path: &Path, ledger: &Path, output: &Path) -> Result<Self, String> {
        let canonicalize = |path: &Path| {
            fs::canonicalize(path).map_err(|err| format!("{}: {err}", path.display()))
        };
        let ledger = canonicalize(ledger)?;
        let output = canonicalize(output)?;
        if output.starts_with(&ledger) || ledger.starts_with(&output) {
            return Err("recovery output must be separate from the input ledger".into());
        }
        if fs::read_dir(&output)
            .map_err(|err| err.to_string())?
            .next()
            .is_some()
        {
            return Err("recovery output directory must be empty".into());
        }
        let plan = File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
        serde_json::from_reader(plan).map_err(|err| format!("{}: {err}", path.display()))
    }

    pub(crate) fn apply(&self, parent: Arc<Bank>, genesis_hash: Hash) -> Result<Bank, String> {
        if genesis_hash != self.genesis_hash {
            return Err(format!("genesis hash mismatch: got {genesis_hash}"));
        }
        if parent.slot() != self.source_slot || parent.hash() != self.source_bank_hash {
            return Err(format!(
                "source bank mismatch: got slot {}, bank hash {}",
                parent.slot(),
                parent.hash()
            ));
        }
        self.validate_keys()?;
        let identity = self.load_account(&parent, &self.new_identity, &system_program::id())?;
        let minimum_balance = parent
            .rent_collector()
            .rent
            .minimum_balance(0)
            .saturating_add(parent.get_lamports_per_signature());
        if !identity.data().is_empty() || identity.lamports() < minimum_balance {
            return Err("new identity must be a system wallet already funded for votes".into());
        }

        let live_votes = parent.vote_accounts();
        let mut staked = live_votes.iter().filter(|(_, (stake, _))| *stake > 0);
        let Some((vote_address, (effective_stake, _))) = staked.next() else {
            return Err("source bank has no active stake".into());
        };
        if *vote_address != self.vote_account || staked.next().is_some() {
            return Err("recovery requires exactly one vote account with active stake".into());
        }
        let effective_stake = *effective_stake;
        let vote = self.rotate_vote(&parent)?;
        let stake = self.rotate_stake(&parent, effective_stake)?;
        let original_shred_version =
            compute_shred_version(&genesis_hash, Some(&parent.hard_forks()));
        let bank = Bank::new_for_validator_recovery(
            parent,
            &self.new_identity,
            [(&self.vote_account, &vote), (&self.stake_account, &stake)],
        )?;
        if compute_shred_version(&genesis_hash, Some(&bank.hard_forks())) == original_shred_version
        {
            return Err("recovery shred version collides with the source fork".into());
        }
        self.verify_restart(&bank, effective_stake)?;
        println!(
            "Rehearsal: active stake {effective_stake} lamports, vote account {} balance {}, \
             stake account {} balance {}",
            self.vote_account,
            vote.lamports(),
            self.stake_account,
            stake.lamports(),
        );
        Ok(bank)
    }

    fn validate_keys(&self) -> Result<(), String> {
        let addresses = [
            self.old_identity,
            self.new_identity,
            self.vote_account,
            self.stake_account,
        ];
        if addresses
            .iter()
            .enumerate()
            .any(|(i, key)| *key == Pubkey::default() || addresses[..i].contains(key))
            || [
                self.vote_withdrawer,
                self.new_vote_withdrawer,
                self.new_staker,
                self.new_stake_withdrawer,
            ]
            .iter()
            .any(|key| *key == Pubkey::default() || addresses.contains(key))
        {
            return Err(
                "account addresses and hot identities must be distinct from recovery authorities"
                    .into(),
            );
        }
        if self.new_vote_withdrawer == self.vote_withdrawer {
            return Err("new vote withdrawer must replace the compromised withdrawer".into());
        }
        Ok(())
    }

    fn load_account(
        &self,
        bank: &Bank,
        address: &Pubkey,
        owner: &Pubkey,
    ) -> Result<AccountSharedData, String> {
        bank.get_account(address)
            .filter(|account| account.owner() == owner && !account.executable())
            .ok_or_else(|| format!("missing account or unexpected owner at {address}"))
    }

    fn rotate_vote(&self, bank: &Bank) -> Result<AccountSharedData, String> {
        let mut account =
            self.load_account(bank, &self.vote_account, &solana_vote_program::id())?;
        let mut state = vote_state::from(&account).ok_or("invalid source vote account")?;
        if state.node_pubkey != self.old_identity
            || state.get_authorized_voter(bank.epoch()) != Some(self.old_identity)
            || state.authorized_withdrawer != self.vote_withdrawer
        {
            return Err("source vote account identity or authorities do not match the plan".into());
        }
        state.node_pubkey = self.new_identity;
        state.authorized_withdrawer = self.new_vote_withdrawer;
        // Clear all pending authorizations, not just the current compromised voter.
        state.authorized_voters = VoteState::new(
            &VoteInit {
                authorized_voter: self.new_identity,
                ..VoteInit::default()
            },
            &bank.clock(),
        )
        .authorized_voters;
        let version = if account.data().len() >= VoteStateVersions::vote_state_size_of(true) {
            VoteStateVersions::new_current(state)
        } else {
            VoteStateVersions::V1_14_11(Box::new(VoteState1_14_11::from(state)))
        };
        account.data_as_mut_slice().fill(0);
        vote_state::to(&version, &mut account).ok_or("replacement vote state does not fit")?;
        Ok(account)
    }

    fn rotate_stake(&self, bank: &Bank, effective_stake: u64) -> Result<AccountSharedData, String> {
        let mut account = self.load_account(bank, &self.stake_account, &stake_program::id())?;
        let StakeStateV2::Stake(mut meta, mut stake, flags) = account
            .state()
            .map_err(|err| format!("invalid source stake account: {err}"))?
        else {
            return Err("source stake account is not delegated".into());
        };
        if stake.delegation.voter_pubkey != self.vote_account
            || meta.authorized.staker != self.old_identity
            || meta.authorized.withdrawer != self.old_identity
            || meta.lockup.custodian == self.old_identity
        {
            return Err("source stake delegation or authorities do not match the plan".into());
        }
        if effective_stake > stake.delegation.stake
            || effective_stake > account.lamports().saturating_sub(meta.rent_exempt_reserve)
        {
            return Err("source stake account cannot back the existing effective stake".into());
        }
        meta.authorized.staker = self.new_staker;
        meta.authorized.withdrawer = self.new_stake_withdrawer;
        // Save the active weight at the source, not the pre-cooldown delegation amount.
        stake.delegation.stake = effective_stake;
        stake.delegation.activation_epoch = Epoch::MAX;
        stake.delegation.deactivation_epoch = Epoch::MAX;
        account
            .set_state(&StakeStateV2::Stake(meta, stake, flags))
            .map_err(|err| format!("cannot serialize replacement stake: {err}"))?;
        Ok(account)
    }

    fn verify_restart(&self, bank: &Bank, effective_stake: u64) -> Result<(), String> {
        let next_epoch = bank.epoch() + 1;
        for epoch in [bank.epoch(), next_epoch] {
            let stakes = bank
                .epoch_stakes(epoch)
                .ok_or("missing restart epoch stakes")?;
            if stakes.total_stake() != effective_stake
                || stakes.vote_account_stake(&self.vote_account) != effective_stake
                || stakes.node_id_to_stake(&self.new_identity) != Some(effective_stake)
                || stakes.epoch_authorized_voters().get(&self.vote_account)
                    != Some(&self.new_identity)
            {
                return Err(format!(
                    "unexpected restart stake or voter for epoch {epoch}"
                ));
            }
        }
        let first = bank
            .slot()
            .checked_add(1)
            .ok_or("first restart slot overflow")?;
        let boundary = bank.epoch_schedule().get_first_slot_in_epoch(next_epoch);
        for slot in [first, boundary] {
            if slot_leader_at(slot, bank) != Some(self.new_identity) {
                return Err(format!("new identity is not scheduled to lead slot {slot}"));
            }
        }
        println!(
            "Rehearsal: scheduled leader {} at slots {first} and {boundary}",
            self.new_identity
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        solana_genesis_config::GenesisConfig,
        solana_ledger::{
            get_tmp_ledger_path_auto_delete, leader_schedule_cache::LeaderScheduleCache,
        },
        solana_rent::Rent,
        solana_runtime::{snapshot_bank_utils, snapshot_config::SnapshotConfig},
        solana_stake_program::stake_state,
    };

    fn fixture() -> (GenesisConfig, RecoveryPlan) {
        let mut plan = RecoveryPlan {
            genesis_hash: Hash::default(),
            source_slot: 1,
            source_bank_hash: Hash::default(),
            old_identity: Pubkey::new_unique(),
            new_identity: Pubkey::new_unique(),
            vote_account: Pubkey::new_unique(),
            vote_withdrawer: Pubkey::new_unique(),
            new_vote_withdrawer: Pubkey::new_unique(),
            stake_account: Pubkey::new_unique(),
            new_staker: Pubkey::new_unique(),
            new_stake_withdrawer: Pubkey::new_unique(),
        };
        let rent = Rent::default();
        let mut vote = vote_state::create_account_with_authorized(
            &plan.old_identity,
            &plan.old_identity,
            &plan.vote_withdrawer,
            100,
            1_000_000_000,
        );
        let mut votes = vote_state::from(&vote).unwrap();
        votes.epoch_credits = vec![(0, 7, 0)];
        votes
            .set_new_authorized_voter(&Pubkey::new_unique(), 0, 2, |_| Ok(()))
            .unwrap();
        vote_state::to(&VoteStateVersions::new_current(votes), &mut vote).unwrap();

        let mut stake = stake_state::create_account(
            &plan.old_identity,
            &plan.vote_account,
            &vote,
            &rent,
            500_000_000,
        );
        let StakeStateV2::Stake(meta, mut delegation, flags) = stake_state::from(&stake).unwrap()
        else {
            unreachable!();
        };
        delegation.delegation.deactivation_epoch = 0;
        stake
            .set_state(&StakeStateV2::Stake(meta, delegation, flags))
            .unwrap();
        let wallet = || AccountSharedData::new(1_000_000_000, 0, &system_program::id());
        let genesis = GenesisConfig {
            accounts: [
                (plan.old_identity, wallet().into()),
                (plan.new_identity, wallet().into()),
                (plan.vote_account, vote.into()),
                (plan.stake_account, stake.into()),
            ]
            .into(),
            rent,
            ..GenesisConfig::default()
        };
        plan.genesis_hash = genesis.hash();
        plan.source_bank_hash = source_bank(&genesis).hash();
        (genesis, plan)
    }

    fn source_bank(genesis: &GenesisConfig) -> Arc<Bank> {
        let complete_bank = |bank: Bank| {
            for _ in 0..bank.ticks_per_slot() {
                bank.register_default_tick_for_test();
            }
            bank.freeze();
            Arc::new(bank)
        };
        let genesis_bank = complete_bank(Bank::new_for_tests(genesis));
        let collector = *genesis_bank.collector_id();
        complete_bank(Bank::new_from_parent(genesis_bank, &collector, 1))
    }

    #[test]
    fn preserves_lamports_and_history_and_replaces_active_schedule() {
        let (genesis, plan) = fixture();
        let source = source_bank(&genesis);
        let bank = plan.apply(Arc::clone(&source), genesis.hash()).unwrap();
        assert_eq!(bank.capitalization(), source.capitalization());
        for key in [
            plan.old_identity,
            plan.new_identity,
            plan.vote_account,
            plan.stake_account,
        ] {
            assert_eq!(bank.get_balance(&key), source.get_balance(&key));
        }
        let read_vote =
            |bank: &Bank| vote_state::from(&bank.get_account(&plan.vote_account).unwrap()).unwrap();
        let before = read_vote(&source);
        let after = read_vote(&bank);
        assert_eq!(after.votes, before.votes);
        assert_eq!(after.epoch_credits, before.epoch_credits);
        assert_eq!(after.root_slot, before.root_slot);
        assert_eq!(after.authorized_withdrawer, plan.new_vote_withdrawer);
        assert_ne!(after.authorized_withdrawer, plan.vote_withdrawer);
        assert_eq!(after.get_authorized_voter(2), Some(plan.new_identity));
        let stake = bank.get_account(&plan.stake_account).unwrap();
        let StakeStateV2::Stake(meta, stake, _) = stake_state::from(&stake).unwrap() else {
            unreachable!();
        };
        assert_eq!(meta.authorized.staker, plan.new_staker);
        assert_eq!(meta.authorized.withdrawer, plan.new_stake_withdrawer);
        assert_eq!(stake.delegation.deactivation_epoch, Epoch::MAX);
        assert_eq!(
            bank.epoch_authorized_voter(&plan.vote_account),
            Some(&plan.new_identity)
        );
        let leaders = LeaderScheduleCache::new_from_bank(&bank);
        assert_eq!(
            leaders.slot_leader_at(bank.slot() + 1, Some(&bank)),
            Some(plan.new_identity)
        );
        let repeat = plan.apply(source_bank(&genesis), genesis.hash()).unwrap();
        assert_eq!(repeat.hash(), bank.hash());
        assert_eq!(repeat.last_blockhash(), bank.last_blockhash());
        assert_eq!(
            compute_shred_version(&genesis.hash(), Some(&bank.hard_forks())),
            compute_shred_version(&genesis.hash(), Some(&repeat.hard_forks())),
        );
        assert_eq!(bank.hard_forks().iter().last().unwrap().0, bank.slot());
    }

    #[test]
    fn snapshot_roundtrip_keeps_stake_and_restart_schedule() {
        let (genesis, plan) = fixture();
        let source = source_bank(&genesis);
        let effective_stake = source.vote_accounts()[&plan.vote_account].0;
        let bank = plan.apply(source, genesis.hash()).unwrap();
        let dir = get_tmp_ledger_path_auto_delete!();
        let snapshots = dir.path().join("bank-snapshots");
        let archives = dir.path().join("archives");
        let accounts = dir.path().join("accounts");
        for path in [&snapshots, &archives, &accounts] {
            fs::create_dir_all(path).unwrap();
        }
        let archive = snapshot_bank_utils::bank_to_full_snapshot_archive(
            &snapshots,
            &bank,
            None,
            archives.clone(),
            archives,
            SnapshotConfig::default().archive_format,
        )
        .unwrap();
        let (restored, _) = snapshot_bank_utils::bank_from_snapshot_archives(
            &[accounts],
            &snapshots,
            &archive,
            None,
            &genesis,
            &Default::default(),
            None,
            None,
            None,
            false,
            false,
            false,
            false,
            None,
            None,
            Arc::default(),
        )
        .unwrap();
        restored.wait_for_initial_accounts_hash_verification_completed_for_tests();
        plan.verify_restart(&restored, effective_stake).unwrap();
        assert_eq!(restored.hash(), bank.hash());
        assert_eq!(restored.capitalization(), bank.capitalization());
    }

    #[test]
    fn rejects_wrong_source_and_compromised_authorities() {
        let (genesis, mut plan) = fixture();
        assert!(plan
            .apply(source_bank(&genesis), Hash::new_unique())
            .is_err());
        plan.source_slot = 2;
        assert!(plan.apply(source_bank(&genesis), genesis.hash()).is_err());
        plan.source_slot = 1;
        plan.new_stake_withdrawer = plan.old_identity;
        assert!(plan.apply(source_bank(&genesis), genesis.hash()).is_err());
    }
}
