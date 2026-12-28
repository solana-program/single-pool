#![allow(clippy::arithmetic_side_effects)]
#![allow(clippy::uninlined_format_args)]

use {
    clap::{ArgMatches, CommandFactory, Parser},
    solana_borsh::v1::try_from_slice_unchecked,
    solana_clap_v3_utils::{
        input_parsers::{signer::SignerSource, Amount},
        keypair::signer_from_source,
    },
    solana_client::{
        rpc_config::RpcProgramAccountsConfig,
        rpc_filter::{Memcmp, RpcFilterType},
    },
    solana_keypair::Keypair,
    solana_pubkey::Pubkey,
    solana_remote_wallet::remote_wallet::RemoteWalletManager,
    solana_signature::Signature,
    solana_signer::Signer,
    solana_stake_interface::{self as stake, state::StakeStateV2},
    solana_transaction::Transaction,
    solana_vote_interface::{program as vote_program, state::VoteStateV4},
    spl_associated_token_account_interface::{
        address::get_associated_token_address_with_program_id,
        instruction::create_associated_token_account,
    },
    spl_single_pool::{
        self, find_pool_address, find_pool_mint_address, find_pool_onramp_address,
        find_pool_stake_address, instruction::SinglePoolInstruction, state::SinglePool,
    },
    spl_token_interface as spl_token,
    std::{rc::Rc, sync::Arc},
};

mod config;
use config::*;

mod cli;
use cli::*;

mod output;
use output::*;

mod quarantine;

#[tokio::main]
async fn main() -> Result<(), Error> {
    let cli = Cli::parse();
    let matches = Cli::command().get_matches();
    let mut wallet_manager = None;

    let config = Config::new(cli.clone(), matches.clone(), &mut wallet_manager);

    solana_logger::setup_with_default("solana=info");

    let res = cli
        .command
        .execute(&config, &matches, &mut wallet_manager)
        .await?;
    println!("{}", res);

    Ok(())
}

pub type CommandResult = Result<String, Error>;

impl Command {
    pub async fn execute(
        self,
        config: &Config,
        matches: &ArgMatches,
        wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
    ) -> CommandResult {
        match self {
            Command::Manage(command) => match command.manage {
                ManageCommand::Initialize(command_config) => {
                    command_initialize(config, command_config).await
                }
                ManageCommand::ReplenishPool(command_config) => {
                    command_replenish_pool(config, command_config).await
                }
                ManageCommand::CreateTokenMetadata(command_config) => {
                    command_create_metadata(config, command_config).await
                }
                ManageCommand::UpdateTokenMetadata(command_config) => {
                    command_update_metadata(config, command_config, matches, wallet_manager).await
                }
                ManageCommand::CreateOnRamp(command_config) => {
                    command_create_onramp(config, command_config).await
                }
            },
            Command::Deposit(command_config) => {
                command_deposit(config, command_config, matches, wallet_manager).await
            }
            Command::Withdraw(command_config) => {
                command_withdraw(config, command_config, matches, wallet_manager).await
            }
            Command::Display(command_config) => command_display(config, command_config).await,
            Command::DepositSol(command_config) => {
                command_deposit_sol(config, command_config, matches, wallet_manager).await
            }
        }
    }
}

// use the default signer only if no other signer was requested
fn signer_or_default(
    source: Option<SignerSource>,
    name: &str,
    default_signer: Arc<dyn Signer>,
    matches: &ArgMatches,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> Result<Arc<dyn Signer>, Error> {
    let Some(source) = source else {
        return Ok(default_signer);
    };

    signer_from_source(matches, &source, name, wallet_manager)
        .map(Arc::from)
        .map_err(|err| format!("Failed to load {}: {}", name, err).into())
}

// initialize a new stake pool for a vote account
async fn command_initialize(config: &Config, command_config: InitializeCli) -> CommandResult {
    let payer = config.fee_payer()?;
    let vote_account_address = command_config.vote_account_address;

    println_display(
        config,
        format!(
            "Initializing single-validator stake pool for vote account {}\n",
            vote_account_address,
        ),
    );

    // check if the vote account is valid
    match config.get_initialized_account(vote_account_address).await? {
        Some(vote_account)
            if vote_account.owner == vote_program::id()
                && VoteStateV4::deserialize(&vote_account.data, &vote_account_address).is_ok() => {}
        _ => return Err(format!("{} is not a valid vote account", vote_account_address).into()),
    }

    let pool_address = find_pool_address(&spl_single_pool::id(), &vote_account_address);

    // the pool must not already be initialized
    // we do not use `pool_is_initialized()` because that function is restrictive
    // so its negation would be permissive
    let None = config.get_initialized_account(pool_address).await? else {
        return Err(format!(
            "Pool {} for vote account {} already exists",
            pool_address, vote_account_address
        )
        .into());
    };

    let minimum_pool_balance = quarantine::get_minimum_pool_balance(config).await?;
    let minimum_delegation = config.rpc_client.get_stake_minimum_delegation().await?;

    let mut instructions = spl_single_pool::instruction::initialize(
        &spl_single_pool::id(),
        &vote_account_address,
        &payer.pubkey(),
        &quarantine::get_rent(config).await?,
        minimum_pool_balance,
    );

    // get rid of the CreateMetadata instruction if desired, eg if mpl breaks compat
    if command_config.skip_metadata {
        assert_eq!(
            instructions.last().unwrap().data,
            borsh::to_vec(&SinglePoolInstruction::CreateTokenMetadata).unwrap()
        );

        instructions.pop();
    }

    let transaction = Transaction::new_signed_with_payer(
        &instructions,
        Some(&payer.pubkey()),
        &vec![payer],
        config.rpc_client.get_latest_blockhash().await?,
    );

    let signature = process_transaction(config, transaction).await?;

    Ok(format_output(
        config,
        "Initialize".to_string(),
        StakePoolOutput {
            pool_address,
            vote_account_address,
            net_asset_value: minimum_pool_balance,
            undelegated_lamports: 0,
            token_supply: quarantine::PHANTOM_TOKENS,
            main_stake_dedelegated: false,
            onramp_exists: true,
            minimum_delegation,
            signature,
        },
    ))
}

// replenish pool
async fn command_replenish_pool(config: &Config, command_config: ReplenishCli) -> CommandResult {
    let payer = config.fee_payer()?;
    let pool_address = pool_address_from_args(
        command_config.pool_address,
        command_config.vote_account_address,
    );

    println_display(
        config,
        format!("Replenishing stake accounts for pool {}\n", pool_address),
    );

    let vote_account_address = get_vote_address_from_pool(config, pool_address).await?;

    let instruction =
        spl_single_pool::instruction::replenish_pool(&spl_single_pool::id(), &vote_account_address);
    let transaction = Transaction::new_signed_with_payer(
        &[instruction],
        Some(&payer.pubkey()),
        &vec![payer],
        config.rpc_client.get_latest_blockhash().await?,
    );

    let signature = process_transaction(config, transaction).await?;

    Ok(format_output(
        config,
        "ReplenishPool".to_string(),
        SignatureOutput { signature },
    ))
}

// deposit stake
async fn command_deposit(
    config: &Config,
    command_config: DepositCli,
    matches: &ArgMatches,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> CommandResult {
    let payer = config.fee_payer()?;
    let owner = config.default_signer()?;
    let stake_account_address = command_config.stake_account_address;
    let stake_authority = signer_or_default(
        command_config.stake_withdraw_authority,
        "stake_authority",
        owner.clone(),
        matches,
        wallet_manager,
    )?;
    let lamport_recipient = command_config
        .lamport_recipient_address
        .unwrap_or_else(|| owner.pubkey());

    let current_epoch = config.rpc_client.get_epoch_info().await?.epoch;

    // we originally accepted this because there was the notion of a "canonical"
    // stake account keyed off each wallet/pool combination. now we just derive
    // the pool address from the stake account delegation, but we still allow
    // the pool or vote address to be supplied for optional validation
    let provided_pool_address = command_config.pool_address.or_else(|| {
        command_config
            .vote_account_address
            .map(|address| find_pool_address(&spl_single_pool::id(), &address))
    });

    // now we validate the stake account and definitively resolve the pool address
    let (pool_address, user_stake_active) = if let Some((meta, stake)) =
        quarantine::get_stake_info(config, stake_account_address).await?
    {
        let derived_pool_address =
            find_pool_address(&spl_single_pool::id(), &stake.delegation.voter_pubkey);

        if let Some(provided_pool_address) = provided_pool_address {
            if provided_pool_address != derived_pool_address {
                return Err(format!(
                    "Provided pool address {} does not match stake account-derived address {}",
                    provided_pool_address, derived_pool_address,
                )
                .into());
            }
        }

        if meta.authorized.withdrawer != stake_authority.pubkey() {
            return Err(format!(
                "Incorrect withdraw authority for stake account {}: got {}, expected {}",
                stake_account_address,
                meta.authorized.withdrawer,
                stake_authority.pubkey(),
            )
            .into());
        }

        if stake.delegation.deactivation_epoch < u64::MAX {
            return Err(format!(
                "Stake account {} is deactivating or deactivated",
                stake_account_address
            )
            .into());
        }

        (
            derived_pool_address,
            stake.delegation.activation_epoch <= current_epoch,
        )
    } else {
        return Err(format!("Could not find stake account {}", stake_account_address).into());
    };

    println_display(
        config,
        format!(
            "Depositing stake from account {} into pool {}\n",
            stake_account_address, pool_address
        ),
    );

    pool_is_initialized(config, pool_address).await?;

    let pool_stake_address = find_pool_stake_address(&spl_single_pool::id(), &pool_address);
    let pool_stake_active = quarantine::get_stake_info(config, pool_stake_address)
        .await?
        .unwrap()
        .1
        .delegation
        .activation_epoch
        <= current_epoch;

    if user_stake_active != pool_stake_active {
        return Err("Activation status mismatch; try again next epoch".into());
    }

    let mut instructions = vec![];

    // use token account provided, or get/create the associated account for the client keypair
    let pool_mint_address = find_pool_mint_address(&spl_single_pool::id(), &pool_address);
    let token_account_address = if let Some(account) = command_config.token_account_address {
        account
    } else {
        let ata_address = get_associated_token_address_with_program_id(
            &owner.pubkey(),
            &pool_mint_address,
            &spl_token::id(),
        );
        if quarantine::get_token_info(config, ata_address, pool_mint_address)
            .await?
            .is_none()
        {
            instructions.push(create_associated_token_account(
                &payer.pubkey(),
                &owner.pubkey(),
                &pool_mint_address,
                &spl_token::id(),
            ));
        }
        ata_address
    };

    let previous_token_amount =
        quarantine::get_token_info(config, token_account_address, pool_mint_address)
            .await?
            .map(|token_account| token_account.amount)
            .unwrap_or(0);

    instructions.extend(spl_single_pool::instruction::deposit(
        &spl_single_pool::id(),
        &pool_address,
        &stake_account_address,
        &token_account_address,
        &lamport_recipient,
        &stake_authority.pubkey(),
    ));

    let mut signers = vec![];
    for signer in [payer.clone(), stake_authority] {
        if !signers.contains(&signer) {
            signers.push(signer);
        }
    }

    let transaction = Transaction::new_signed_with_payer(
        &instructions,
        Some(&payer.pubkey()),
        &signers,
        config.rpc_client.get_latest_blockhash().await?,
    );

    let signature = process_transaction(config, transaction).await?;

    let token_amount = if config.dry_run {
        None
    } else {
        Some(
            quarantine::get_token_info(config, token_account_address, pool_mint_address)
                .await?
                .map(|token_account| token_account.amount)
                .unwrap_or(0)
                - previous_token_amount,
        )
    };

    Ok(format_output(
        config,
        "Deposit".to_string(),
        DepositOutput {
            pool_address,
            token_amount,
            signature,
        },
    ))
}

// withdraw stake
async fn command_withdraw(
    config: &Config,
    command_config: WithdrawCli,
    matches: &ArgMatches,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> CommandResult {
    let payer = config.fee_payer()?;
    let owner = config.default_signer()?;
    let token_authority = signer_or_default(
        command_config.token_authority,
        "token_authority",
        owner.clone(),
        matches,
        wallet_manager,
    )?;
    let stake_authority_address = command_config
        .stake_authority_address
        .unwrap_or_else(|| owner.pubkey());

    let stake_account = Keypair::new();
    let stake_account_address = stake_account.pubkey();

    // since we can't infer pool from token account, the withdraw invocation is
    // rather simpler first get the pool address
    let pool_address = pool_address_from_args(
        command_config.pool_address,
        command_config.vote_account_address,
    );

    pool_is_initialized(config, pool_address).await?;

    let pool_mint_address = find_pool_mint_address(&spl_single_pool::id(), &pool_address);
    let token_account_address = command_config.token_account_address.unwrap_or_else(|| {
        get_associated_token_address_with_program_id(
            &owner.pubkey(),
            &pool_mint_address,
            &spl_token::id(),
        )
    });

    let Some(token_account) =
        quarantine::get_token_info(config, token_account_address, pool_mint_address).await?
    else {
        return Err(format!("Token account {} does not exist", token_account_address).into());
    };

    let token_amount = match command_config.token_amount.sol_to_lamport() {
        Amount::All => token_account.amount,
        Amount::Raw(amount) => amount,
        Amount::Decimal(_) => unreachable!(),
    };

    println_display(
        config,
        format!(
            "Withdrawing from pool {} into new stake account {}; burning {} tokens from {}\n",
            pool_address, stake_account_address, token_amount, token_account_address,
        ),
    );

    if token_amount == 0 {
        return Err("Cannot withdraw zero tokens".into());
    }

    if token_amount > token_account.amount {
        return Err(format!(
            "Withdraw amount {} exceeds tokens in account ({})",
            token_amount, token_account.amount,
        )
        .into());
    }

    // note a delegate authority is not allowed here because we must authorize the pool authority
    if token_account.owner != token_authority.pubkey() {
        return Err(format!(
            "Invalid token authority: got {}, actual {}",
            token_account.owner,
            token_authority.pubkey(),
        )
        .into());
    }

    // create a blank stake account to withdraw into
    let mut instructions = vec![
        quarantine::create_uninitialized_stake_account_instruction(
            config,
            &payer.pubkey(),
            &stake_account_address,
        )
        .await?,
    ];

    // perform the withdrawal
    instructions.extend(spl_single_pool::instruction::withdraw(
        &spl_single_pool::id(),
        &pool_address,
        &stake_account_address,
        &stake_authority_address,
        &token_account_address,
        &token_authority.pubkey(),
        token_amount,
    ));

    // possibly deactivate the new stake account
    if command_config.deactivate {
        instructions.push(stake::instruction::deactivate_stake(
            &stake_account_address,
            &stake_authority_address,
        ));
    }

    let mut signers = vec![];
    for signer in [payer.as_ref(), token_authority.as_ref(), &stake_account] {
        if !signers.contains(&signer) {
            signers.push(signer);
        }
    }

    let transaction = Transaction::new_signed_with_payer(
        &instructions,
        Some(&payer.pubkey()),
        &signers,
        config.rpc_client.get_latest_blockhash().await?,
    );

    let signature = process_transaction(config, transaction).await?;

    let stake_amount = if config.dry_run {
        None
    } else if let Some((_, stake)) =
        quarantine::get_stake_info(config, stake_account_address).await?
    {
        Some(stake.delegation.stake)
    } else {
        Some(0)
    };

    Ok(format_output(
        config,
        "Withdraw".to_string(),
        WithdrawOutput {
            pool_address,
            stake_account_address,
            stake_amount,
            signature,
        },
    ))
}

// create token metadata
async fn command_create_metadata(
    config: &Config,
    command_config: CreateMetadataCli,
) -> CommandResult {
    let payer = config.fee_payer()?;

    // first get the pool address
    // i dont check metadata because i dont want to get entangled with mpl
    let pool_address = pool_address_from_args(
        command_config.pool_address,
        command_config.vote_account_address,
    );

    println_display(
        config,
        format!(
            "Creating default token metadata for pool {}\n",
            pool_address
        ),
    );

    pool_is_initialized(config, pool_address).await?;

    // and... i guess thats it?

    let instruction = spl_single_pool::instruction::create_token_metadata(
        &spl_single_pool::id(),
        &pool_address,
        &payer.pubkey(),
    );

    let transaction = Transaction::new_signed_with_payer(
        &[instruction],
        Some(&payer.pubkey()),
        &vec![payer],
        config.rpc_client.get_latest_blockhash().await?,
    );

    let signature = process_transaction(config, transaction).await?;

    Ok(format_output(
        config,
        "CreateTokenMetadata".to_string(),
        SignatureOutput { signature },
    ))
}

// update token metadata
async fn command_update_metadata(
    config: &Config,
    command_config: UpdateMetadataCli,
    matches: &ArgMatches,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> CommandResult {
    let payer = config.fee_payer()?;
    let owner = config.default_signer()?;
    let authorized_withdrawer = signer_or_default(
        command_config.authorized_withdrawer,
        "authorized_withdrawer",
        owner,
        matches,
        wallet_manager,
    )?;

    // first get the pool address
    // i dont check metadata because i dont want to get entangled with mpl
    let pool_address = pool_address_from_args(
        command_config.pool_address,
        command_config.vote_account_address,
    );

    println_display(
        config,
        format!("Updating token metadata for pool {}\n", pool_address),
    );

    // we always need the vote account
    let vote_account_address = get_vote_address_from_pool(config, pool_address).await?;

    if let Some(vote_account_data) = config.get_initialized_account(vote_account_address).await? {
        let vote_account =
            VoteStateV4::deserialize(&vote_account_data.data, &vote_account_address)?;

        if authorized_withdrawer.pubkey() != vote_account.authorized_withdrawer {
            return Err(format!(
                "Invalid authorized withdrawer: got {}, actual {}",
                authorized_withdrawer.pubkey(),
                vote_account.authorized_withdrawer,
            )
            .into());
        }
    } else {
        return Err(format!("Vote account {} does not exist", vote_account_address).into());
    }

    let instruction = spl_single_pool::instruction::update_token_metadata(
        &spl_single_pool::id(),
        &vote_account_address,
        &authorized_withdrawer.pubkey(),
        command_config.token_name,
        command_config.token_symbol,
        command_config.token_uri.unwrap_or_default(),
    );

    let mut signers = vec![];
    for signer in [payer.clone(), authorized_withdrawer] {
        if !signers.contains(&signer) {
            signers.push(signer);
        }
    }

    let transaction = Transaction::new_signed_with_payer(
        &[instruction],
        Some(&payer.pubkey()),
        &signers,
        config.rpc_client.get_latest_blockhash().await?,
    );

    let signature = process_transaction(config, transaction).await?;

    Ok(format_output(
        config,
        "UpdateTokenMetadata".to_string(),
        SignatureOutput { signature },
    ))
}

// display stake pool(s)
async fn command_display(config: &Config, command_config: DisplayCli) -> CommandResult {
    let stake_rent_exempt_reserve = config
        .rpc_client
        .get_minimum_balance_for_rent_exemption(StakeStateV2::size_of())
        .await?;
    let current_epoch = config.rpc_client.get_epoch_info().await?.epoch;
    let minimum_delegation = config.rpc_client.get_stake_minimum_delegation().await?;

    let pool_and_vote_addresses = if command_config.all {
        // the filter isn't necessary now but makes the cli forward-compatible
        #[allow(deprecated)]
        let pools = config
            .rpc_client
            .get_program_ui_accounts_with_config(
                &spl_single_pool::id(),
                RpcProgramAccountsConfig {
                    filters: Some(vec![RpcFilterType::Memcmp(Memcmp::new_raw_bytes(
                        0,
                        vec![1],
                    ))]),
                    ..RpcProgramAccountsConfig::default()
                },
            )
            .await?;

        let mut pool_and_vote_addresses = vec![];
        for pool in pools.into_iter() {
            let vote_account_address =
                try_from_slice_unchecked::<SinglePool>(&pool.1.data.decode().unwrap())?
                    .vote_account_address;
            pool_and_vote_addresses.push((pool.0, vote_account_address));
        }

        pool_and_vote_addresses
    } else {
        let pool_address = pool_address_from_args(
            command_config.pool_address,
            command_config.vote_account_address,
        );

        vec![(
            pool_address,
            get_vote_address_from_pool(config, pool_address).await?,
        )]
    };

    if pool_and_vote_addresses.len() > 100 {
        return Err(
            "Displaying more than 100 pools is not implemented; if you see \
            this error, feel free to open an issue in the SVSP repo."
                .into(),
        );
    }

    let stake_summaries = {
        let stake_addresses = pool_and_vote_addresses
            .iter()
            .map(|(pool_address, _)| find_pool_stake_address(&spl_single_pool::id(), pool_address))
            .collect::<Vec<_>>();

        quarantine::get_stake_summaries(
            config,
            &stake_addresses,
            stake_rent_exempt_reserve,
            current_epoch,
        )
        .await?
    };

    let onramp_summaries = {
        let onramp_addresses = pool_and_vote_addresses
            .iter()
            .map(|(pool_address, _)| find_pool_onramp_address(&spl_single_pool::id(), pool_address))
            .collect::<Vec<_>>();

        quarantine::get_stake_summaries(
            config,
            &onramp_addresses,
            stake_rent_exempt_reserve,
            current_epoch,
        )
        .await?
    };

    let token_supplies = {
        let mint_addresses = pool_and_vote_addresses
            .iter()
            .map(|(pool_address, _)| find_pool_mint_address(&spl_single_pool::id(), pool_address))
            .collect::<Vec<_>>();

        quarantine::get_token_supplies(config, &mint_addresses).await?
    };

    let mut displays = vec![];
    for ((((pool_address, vote_account_address), stake_summary), onramp_summary), token_supply) in
        pool_and_vote_addresses
            .into_iter()
            .zip(stake_summaries)
            .zip(onramp_summaries)
            .zip(token_supplies)
    {
        let net_asset_value = stake_summary.nav(onramp_summary);
        let undelegated_lamports = stake_summary.excess_lamports(onramp_summary);

        displays.push(StakePoolOutput {
            pool_address,
            vote_account_address,
            net_asset_value,
            undelegated_lamports,
            token_supply,
            main_stake_dedelegated: stake_summary.dedelegated,
            onramp_exists: onramp_summary.exists,
            minimum_delegation,
            signature: None,
        });
    }

    if command_config.all {
        Ok(format_output(
            config,
            "DisplayAll".to_string(),
            StakePoolListOutput(displays),
        ))
    } else {
        Ok(format_output(
            config,
            "Display".to_string(),
            displays.remove(0),
        ))
    }
}

// create pool on-ramp
async fn command_create_onramp(config: &Config, command_config: CreateOnRampCli) -> CommandResult {
    let payer = config.fee_payer()?;

    let pool_address = pool_address_from_args(
        command_config.pool_address,
        command_config.vote_account_address,
    );
    let onramp_address = find_pool_onramp_address(&spl_single_pool::id(), &pool_address);

    println_display(
        config,
        format!(
            "Creating onramp stake account {} for pool {}\n",
            onramp_address, pool_address
        ),
    );

    pool_is_initialized(config, pool_address).await?;

    if config
        .get_initialized_account(onramp_address)
        .await?
        .is_some()
    {
        return Err(format!(
            "Pool {} onramp {} already exists",
            pool_address, onramp_address
        )
        .into());
    }

    let instructions = spl_single_pool::instruction::create_pool_onramp(
        &spl_single_pool::id(),
        &pool_address,
        &payer.pubkey(),
        &quarantine::get_rent(config).await?,
    );

    let transaction = Transaction::new_signed_with_payer(
        &instructions,
        Some(&payer.pubkey()),
        &vec![payer],
        config.rpc_client.get_latest_blockhash().await?,
    );

    let signature = process_transaction(config, transaction).await?;

    Ok(format_output(
        config,
        "InitializePoolOnRamp".to_string(),
        SignatureOutput { signature },
    ))
}

// deposit liquid sol
async fn command_deposit_sol(
    config: &Config,
    command_config: DepositSolCli,
    matches: &ArgMatches,
    wallet_manager: &mut Option<Rc<RemoteWalletManager>>,
) -> CommandResult {
    let payer = config.fee_payer()?;
    let owner = config.default_signer()?;

    let deposit_source = signer_or_default(
        command_config.from,
        "from",
        owner.clone(),
        matches,
        wallet_manager,
    )?;

    let deposit_amount = command_config.lamports;

    let pool_address = pool_address_from_args(
        command_config.pool_address,
        command_config.vote_account_address,
    );

    let pool_stake_address = find_pool_stake_address(&spl_single_pool::id(), &pool_address);
    let onramp_address = find_pool_onramp_address(&spl_single_pool::id(), &pool_address);
    let pool_mint_address = find_pool_mint_address(&spl_single_pool::id(), &pool_address);

    pool_is_initialized(config, pool_address).await?;

    let vote_account_address = get_vote_address_from_pool(config, pool_address).await?;

    if config
        .get_initialized_account(onramp_address)
        .await?
        .is_none()
    {
        return Err(format!(
            "Pool {} onramp {} does not exist; run `spl-single-pool manage create-on-ramp ...` \
            to create it",
            pool_address, onramp_address
        )
        .into());
    }

    let current_epoch = config.rpc_client.get_epoch_info().await?.epoch;

    if let Some((_, stake)) = quarantine::get_stake_info(config, pool_stake_address).await? {
        if stake.delegation.activation_epoch >= current_epoch {
            return Err(format!(
                "Pool {} stake {} is still activating; must be fully active",
                pool_address, pool_stake_address
            )
            .into());
        }

        if stake.delegation.deactivation_epoch < u64::MAX {
            return Err(format!(
                "Pool {} stake {} is deactivating or deactivated",
                pool_address, pool_stake_address
            )
            .into());
        }
    } else {
        // pool existence already validated and pool exists => stake exists
        unreachable!();
    };

    {
        let deposit_source_balance = config
            .rpc_client
            .get_account_with_commitment(&deposit_source.pubkey(), config.rpc_client.commitment())
            .await?
            .value
            .map(|account| account.lamports)
            .unwrap_or(0);

        if deposit_source_balance < deposit_amount {
            return Err(format!(
                "Insufficient lamports in {} for deposit: has {}, needs {}",
                deposit_source.pubkey(),
                deposit_source_balance,
                deposit_amount,
            )
            .into());
        }
    }

    println_display(
        config,
        format!(
            "Depositing liquid sol from account {} into pool {}\n",
            deposit_source.pubkey(),
            pool_address
        ),
    );

    let mut instructions = vec![];

    // use token account provided, or get/create the associated account for the client keypair
    let token_account_address = if let Some(account) = command_config.token_account_address {
        account
    } else {
        let ata_address = get_associated_token_address_with_program_id(
            &owner.pubkey(),
            &pool_mint_address,
            &spl_token::id(),
        );
        if quarantine::get_token_info(config, ata_address, pool_mint_address)
            .await?
            .is_none()
        {
            instructions.push(create_associated_token_account(
                &payer.pubkey(),
                &owner.pubkey(),
                &pool_mint_address,
                &spl_token::id(),
            ));
        }
        ata_address
    };

    let previous_token_amount =
        quarantine::get_token_info(config, token_account_address, pool_mint_address)
            .await?
            .map(|token_account| token_account.amount)
            .unwrap_or(0);

    // use escrow account for lamports to avoid exposing wallet signer to program
    let escrow_deposit_account = Keypair::new();

    instructions.extend(spl_single_pool::instruction::deposit_liquid(
        &spl_single_pool::id(),
        &vote_account_address,
        &deposit_source.pubkey(),
        &escrow_deposit_account.pubkey(),
        &token_account_address,
        deposit_amount,
    ));

    let mut signers = vec![];
    for signer in [
        payer.clone(),
        deposit_source,
        Arc::new(escrow_deposit_account),
    ] {
        if !signers.contains(&signer) {
            signers.push(signer);
        }
    }

    let transaction = Transaction::new_signed_with_payer(
        &instructions,
        Some(&payer.pubkey()),
        &signers,
        config.rpc_client.get_latest_blockhash().await?,
    );

    let signature = process_transaction(config, transaction).await?;

    let token_amount = if config.dry_run {
        None
    } else {
        Some(
            quarantine::get_token_info(config, token_account_address, pool_mint_address)
                .await?
                .map(|token_account| token_account.amount)
                .unwrap_or(0)
                - previous_token_amount,
        )
    };

    Ok(format_output(
        config,
        "DepositSol".to_string(),
        DepositOutput {
            pool_address,
            token_amount,
            signature,
        },
    ))
}

async fn get_vote_address_from_pool(
    config: &Config,
    pool_address: Pubkey,
) -> Result<Pubkey, Error> {
    let Some(pool_account) = config.get_initialized_account(pool_address).await? else {
        return Err(format!("Pool {} has not been initialized", pool_address).into());
    };

    if pool_account.owner != spl_single_pool::id() {
        return Err(format!("{} is not owned by the SVSP program", pool_address).into());
    }

    if let Ok(pool) = try_from_slice_unchecked::<SinglePool>(&pool_account.data) {
        Ok(pool.vote_account_address)
    } else {
        Err(format!(
            "{} is owned by the SVSP program but not a valid pool account",
            pool_address
        )
        .into())
    }
}

async fn pool_is_initialized(config: &Config, pool_address: Pubkey) -> Result<(), Error> {
    get_vote_address_from_pool(config, pool_address)
        .await
        .map(|_| ())
}

async fn process_transaction(
    config: &Config,
    transaction: Transaction,
) -> Result<Option<Signature>, Error> {
    if config.dry_run {
        let simulation_data = config.rpc_client.simulate_transaction(&transaction).await?;

        if simulation_data.value.err.is_none() && !config.verbose() {
            println_display(config, "Simulation succeeded".to_string());
        } else {
            let status_str = if simulation_data.value.err.is_some() {
                "FAILED"
            } else {
                "succeeded"
            };

            if let Some(logs) = simulation_data.value.logs {
                for log in logs {
                    println!("    {}", log);
                }
            }

            println!(
                "\nSimulation {}, consumed {} compute units",
                status_str,
                simulation_data.value.units_consumed.unwrap(),
            );
        }

        Ok(None)
    } else {
        Ok(Some(
            config
                .rpc_client
                .send_and_confirm_transaction_with_spinner(&transaction)
                .await?,
        ))
    }
}
