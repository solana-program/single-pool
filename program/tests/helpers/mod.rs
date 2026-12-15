#![allow(dead_code)] // needed because cargo doesn't understand test usage
#![allow(clippy::arithmetic_side_effects)]
#![allow(clippy::uninlined_format_args)]

use {
    solana_account::Account as SolanaAccount,
    solana_clock::Clock,
    solana_hash::Hash,
    solana_keypair::Keypair,
    solana_native_token::LAMPORTS_PER_SOL,
    solana_program_error::ProgramError,
    solana_program_test::*,
    solana_pubkey::Pubkey,
    solana_signer::Signer,
    solana_stake_interface::{
        program as stake_program,
        state::{Authorized, Lockup},
    },
    solana_system_interface::{instruction as system_instruction, program as system_program},
    solana_transaction::Transaction,
    solana_transaction_error::TransactionError,
    solana_vote_interface::{
        instruction as vote_instruction,
        state::{VoteInitV2, VoteStateV4},
    },
    solana_vote_program::vote_state::create_bls_pubkey_and_proof_of_possession,
    spl_associated_token_account_interface::address::get_associated_token_address_with_program_id,
    spl_single_pool::{
        find_pool_address, find_pool_mint_address, find_pool_mint_authority_address,
        find_pool_mpl_authority_address, find_pool_onramp_address, find_pool_stake_address,
        find_pool_stake_authority_address, id, inline_mpl_token_metadata, instruction,
    },
    spl_token_interface as spl_token,
    strum_macros::EnumIter,
};

pub mod token;
pub use token::*;

pub mod stake;
pub use stake::*;

pub const FIRST_NORMAL_EPOCH: u64 = 15;
pub const USER_STARTING_LAMPORTS: u64 = 10_000_000_000_000; // 10k sol

// this is a convenience to test multiple versions that regularly change without updating test cases
// we provide three enum variants, which remain static, and optionally resolve to binary basenames
// tests are written to try all three variants and ignore the ones that dont resolve
// thus, when rolling new stake program versions, one just adds, removes, or changes basename strings
// we must always have a Stable version. there may or may not be a Beta version, depending on release plans
// Edge is not intended to be updated with every BPF Stake commit and probably should almost always be None
// it is intended for if we have two in-flight releases, or a convenient slot for local testing
#[derive(Clone, Copy, Debug, PartialEq, Eq, EnumIter)]
pub enum StakeProgramVersion {
    Stable,
    Beta,
    Edge,
}

impl StakeProgramVersion {
    // by convention, `solana_stake_program-v1.2.3-RC` is a normal build from a tag
    // `solana_stake_program-12345abc` is a build from an arbitrary commit
    // `solana_stake_program-v1.2.3` is the verified build that is on or will go to chain
    pub fn basename(self) -> Option<&'static str> {
        match self {
            Self::Stable => Some("solana_stake_program-v5.0.0"),
            Self::Beta => Some("solana_stake_program-v5.1.0"),
            Self::Edge => None,
        }
    }
}

pub fn program_test(stake_version: StakeProgramVersion) -> Option<ProgramTest> {
    let mut program_test = ProgramTest::default();
    let stake_program = stake_version.basename()?;

    program_test.add_program(stake_program, stake_program::id(), None);
    program_test.add_program("mpl_token_metadata", inline_mpl_token_metadata::id(), None);
    program_test.add_program("spl_single_pool", id(), None);
    program_test.prefer_bpf(true);

    Some(program_test)
}

pub fn program_test_live() -> ProgramTest {
    program_test(StakeProgramVersion::Stable).unwrap()
}

#[derive(Debug, PartialEq)]
pub struct SinglePoolAccounts {
    pub validator: Keypair,
    pub voter: Keypair,
    pub withdrawer: Keypair,
    pub vote_account: Keypair,
    pub pool: Pubkey,
    pub stake_account: Pubkey,
    pub onramp_account: Pubkey,
    pub mint: Pubkey,
    pub stake_authority: Pubkey,
    pub mint_authority: Pubkey,
    pub mpl_authority: Pubkey,
    pub alice: Keypair,
    pub bob: Keypair,
    pub alice_stake: Keypair,
    pub bob_stake: Keypair,
    pub alice_token: Pubkey,
    pub bob_token: Pubkey,
    pub token_program_id: Pubkey,
}
impl SinglePoolAccounts {
    // does everything in initialize_for_deposit plus performs the deposit(s) and
    // creates blank account(s) optionally advances to activation before the
    // deposit
    pub async fn initialize_for_withdraw(
        &self,
        context: &mut ProgramTestContext,
        alice_amount: u64,
        maybe_bob_amount: Option<u64>,
        activate: bool,
    ) -> u64 {
        let minimum_pool_balance = self
            .initialize_for_deposit(context, alice_amount, maybe_bob_amount)
            .await;

        if activate {
            advance_epoch(context).await;
        }

        let instructions = instruction::deposit(
            &id(),
            &self.pool,
            &self.alice_stake.pubkey(),
            &self.alice_token,
            &self.alice.pubkey(),
            &self.alice.pubkey(),
        );
        let transaction = Transaction::new_signed_with_payer(
            &instructions,
            Some(&context.payer.pubkey()),
            &[&context.payer, &self.alice],
            context.last_blockhash,
        );

        context
            .banks_client
            .process_transaction(transaction)
            .await
            .unwrap();

        create_blank_stake_account(
            &mut context.banks_client,
            &context.payer,
            &self.alice,
            &context.last_blockhash,
            &self.alice_stake,
        )
        .await;

        if maybe_bob_amount.is_some() {
            let instructions = instruction::deposit(
                &id(),
                &self.pool,
                &self.bob_stake.pubkey(),
                &self.bob_token,
                &self.bob.pubkey(),
                &self.bob.pubkey(),
            );
            let transaction = Transaction::new_signed_with_payer(
                &instructions,
                Some(&context.payer.pubkey()),
                &[&context.payer, &self.bob],
                context.last_blockhash,
            );

            context
                .banks_client
                .process_transaction(transaction)
                .await
                .unwrap();

            create_blank_stake_account(
                &mut context.banks_client,
                &context.payer,
                &self.bob,
                &context.last_blockhash,
                &self.bob_stake,
            )
            .await;
        }

        minimum_pool_balance
    }

    // does everything in initialize plus creates/delegates one or both stake
    // accounts for our users note this does not advance time, so everything is
    // in an activating state
    pub async fn initialize_for_deposit(
        &self,
        context: &mut ProgramTestContext,
        alice_amount: u64,
        maybe_bob_amount: Option<u64>,
    ) -> u64 {
        let minimum_pool_balance = self.initialize(context).await;

        create_independent_stake_account(
            &mut context.banks_client,
            &context.payer,
            &self.alice,
            &context.last_blockhash,
            &self.alice_stake,
            &Authorized::auto(&self.alice.pubkey()),
            &Lockup::default(),
            alice_amount,
        )
        .await;

        delegate_stake_account(
            &mut context.banks_client,
            &context.payer,
            &context.last_blockhash,
            &self.alice_stake.pubkey(),
            &self.alice,
            &self.vote_account.pubkey(),
        )
        .await;

        if let Some(bob_amount) = maybe_bob_amount {
            create_independent_stake_account(
                &mut context.banks_client,
                &context.payer,
                &self.bob,
                &context.last_blockhash,
                &self.bob_stake,
                &Authorized::auto(&self.bob.pubkey()),
                &Lockup::default(),
                bob_amount,
            )
            .await;

            delegate_stake_account(
                &mut context.banks_client,
                &context.payer,
                &context.last_blockhash,
                &self.bob_stake.pubkey(),
                &self.bob,
                &self.vote_account.pubkey(),
            )
            .await;
        };

        minimum_pool_balance
    }

    // creates a vote account and stake pool for it. also sets up two users with sol
    // and token accounts note this leaves the pool in an activating state.
    // caller can advance to next epoch if they please
    pub async fn initialize(&self, context: &mut ProgramTestContext) -> u64 {
        let second_normal_slot = context.genesis_config().epoch_schedule.first_normal_slot + 1;

        let clock = context.banks_client.get_sysvar::<Clock>().await.unwrap();
        if clock.slot < second_normal_slot {
            context.warp_to_slot(second_normal_slot).unwrap();
        }

        create_vote(
            &mut context.banks_client,
            &context.payer,
            &context.last_blockhash,
            &self.validator,
            &self.voter.pubkey(),
            &self.withdrawer.pubkey(),
            &self.vote_account,
        )
        .await;

        let rent = context.banks_client.get_rent().await.unwrap();
        let minimum_pool_balance = get_minimum_pool_balance(
            &mut context.banks_client,
            &context.payer,
            &context.last_blockhash,
        )
        .await;

        let instructions = instruction::initialize(
            &id(),
            &self.vote_account.pubkey(),
            &context.payer.pubkey(),
            &rent,
            minimum_pool_balance,
        );
        let transaction = Transaction::new_signed_with_payer(
            &instructions,
            Some(&context.payer.pubkey()),
            &[&context.payer],
            context.last_blockhash,
        );

        context
            .banks_client
            .process_transaction(transaction)
            .await
            .unwrap();

        transfer(
            &mut context.banks_client,
            &context.payer,
            &context.last_blockhash,
            &self.alice.pubkey(),
            USER_STARTING_LAMPORTS,
        )
        .await;

        transfer(
            &mut context.banks_client,
            &context.payer,
            &context.last_blockhash,
            &self.bob.pubkey(),
            USER_STARTING_LAMPORTS,
        )
        .await;

        create_ata(
            &mut context.banks_client,
            &context.payer,
            &self.alice.pubkey(),
            &context.last_blockhash,
            &self.mint,
        )
        .await;

        create_ata(
            &mut context.banks_client,
            &context.payer,
            &self.bob.pubkey(),
            &context.last_blockhash,
            &self.mint,
        )
        .await;

        minimum_pool_balance
    }
}
impl Default for SinglePoolAccounts {
    fn default() -> Self {
        let vote_account = Keypair::new();
        let alice = Keypair::new();
        let bob = Keypair::new();
        let pool = find_pool_address(&id(), &vote_account.pubkey());
        let mint = find_pool_mint_address(&id(), &pool);

        Self {
            validator: Keypair::new(),
            voter: Keypair::new(),
            withdrawer: Keypair::new(),
            stake_account: find_pool_stake_address(&id(), &pool),
            onramp_account: find_pool_onramp_address(&id(), &pool),
            pool,
            mint,
            stake_authority: find_pool_stake_authority_address(&id(), &pool),
            mint_authority: find_pool_mint_authority_address(&id(), &pool),
            mpl_authority: find_pool_mpl_authority_address(&id(), &pool),
            vote_account,
            alice_stake: Keypair::new(),
            bob_stake: Keypair::new(),
            alice_token: get_associated_token_address_with_program_id(
                &alice.pubkey(),
                &mint,
                &spl_token::id(),
            ),
            bob_token: get_associated_token_address_with_program_id(
                &bob.pubkey(),
                &mint,
                &spl_token::id(),
            ),
            alice,
            bob,
            token_program_id: spl_token::id(),
        }
    }
}

pub async fn refresh_blockhash(context: &mut ProgramTestContext) {
    context.last_blockhash = context
        .banks_client
        .get_new_latest_blockhash(&context.last_blockhash)
        .await
        .unwrap();
}

pub async fn advance_epoch(context: &mut ProgramTestContext) {
    let root_slot = context.banks_client.get_root_slot().await.unwrap();
    let slots_per_epoch = context.genesis_config().epoch_schedule.slots_per_epoch;
    context.warp_to_slot(root_slot + slots_per_epoch).unwrap();
}

pub async fn get_account(banks_client: &mut BanksClient, pubkey: &Pubkey) -> SolanaAccount {
    banks_client
        .get_account(*pubkey)
        .await
        .expect("client error")
        .expect("account not found")
}

pub async fn create_vote(
    banks_client: &mut BanksClient,
    payer: &Keypair,
    recent_blockhash: &Hash,
    validator: &Keypair,
    voter: &Pubkey,
    withdrawer: &Pubkey,
    vote_account: &Keypair,
) {
    let rent = banks_client.get_rent().await.unwrap();

    let mut instructions = vec![system_instruction::create_account(
        &payer.pubkey(),
        &validator.pubkey(),
        rent.minimum_balance(0),
        0,
        &system_program::id(),
    )];

    let (bls_pubkey, bls_pop) = create_bls_pubkey_and_proof_of_possession(&vote_account.pubkey());
    instructions.append(&mut vote_instruction::create_account_with_config_v2(
        &payer.pubkey(),
        &vote_account.pubkey(),
        &VoteInitV2 {
            node_pubkey: validator.pubkey(),
            authorized_voter: *voter,
            authorized_withdrawer: *withdrawer,
            authorized_voter_bls_pubkey: bls_pubkey,
            authorized_voter_bls_proof_of_possession: bls_pop,
            ..VoteInitV2::default()
        },
        &vote_account.pubkey(),
        &vote_account.pubkey(),
        LAMPORTS_PER_SOL * 100,
        vote_instruction::CreateVoteAccountConfig {
            space: VoteStateV4::size_of() as u64,
            ..Default::default()
        },
    ));

    let transaction = Transaction::new_signed_with_payer(
        &instructions,
        Some(&payer.pubkey()),
        &[validator, vote_account, payer],
        *recent_blockhash,
    );

    // ignore errors for idempotency
    let _ = banks_client.process_transaction(transaction).await;
}

pub async fn transfer(
    banks_client: &mut BanksClient,
    payer: &Keypair,
    recent_blockhash: &Hash,
    recipient: &Pubkey,
    amount: u64,
) {
    let transaction = Transaction::new_signed_with_payer(
        &[system_instruction::transfer(
            &payer.pubkey(),
            recipient,
            amount,
        )],
        Some(&payer.pubkey()),
        &[payer],
        *recent_blockhash,
    );
    banks_client.process_transaction(transaction).await.unwrap();
}

pub async fn replenish(context: &mut ProgramTestContext, vote_account: &Pubkey) {
    let instruction = instruction::replenish_pool(&id(), vote_account);
    let transaction = Transaction::new_signed_with_payer(
        &[instruction],
        Some(&context.payer.pubkey()),
        &[&context.payer],
        context.last_blockhash,
    );

    context
        .banks_client
        .process_transaction(transaction)
        .await
        .unwrap();

    refresh_blockhash(context).await;
}

pub fn check_error<T: Clone + std::fmt::Debug>(got: BanksClientError, expected: T)
where
    ProgramError: TryFrom<T>,
{
    // banks error -> transaction error -> instruction error -> program error
    let got_p: ProgramError = if let TransactionError::InstructionError(_, e) = got.unwrap() {
        e.try_into().unwrap()
    } else {
        panic!(
            "couldn't convert {:?} to ProgramError (expected {:?})",
            got, expected
        );
    };

    // this silly thing is because we can guarantee From<T> has a Debug for T
    // but TryFrom<T> produces Result<T, E> and E may not have Debug. so we can't
    // call unwrap also we use TryFrom because we have to go `instruction
    // error-> program error` because StakeError impls the former but not the
    // latter... and that conversion is merely surjective........
    // infomercial lady: "if only there were a better way!"
    let Ok(expected_p) = expected.clone().try_into() else {
        panic!("could not unwrap {:?}", expected);
    };

    if got_p != expected_p {
        panic!(
            "error comparison failed!\n\nGOT: {:#?} / ({:?})\n\nEXPECTED: {:#?} / ({:?})\n\n",
            got, got_p, expected, expected_p
        );
    }
}
