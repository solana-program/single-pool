#![allow(clippy::arithmetic_side_effects)]

use {
    serial_test::serial,
    solana_cli_config::Config as SolanaConfig,
    solana_client::nonblocking::rpc_client::RpcClient,
    solana_clock::Epoch,
    solana_commitment_config::CommitmentConfig,
    solana_epoch_schedule::MINIMUM_SLOTS_PER_EPOCH,
    solana_keypair::{write_keypair_file, Keypair},
    solana_native_token::LAMPORTS_PER_SOL,
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_signer::Signer,
    solana_stake_interface::instruction as stake_instruction,
    solana_stake_interface::state::{Authorized, Lockup, StakeStateV2},
    solana_system_interface::{instruction as system_instruction, program as system_program},
    solana_transaction::Transaction,
    solana_vote_interface::{
        instruction::{self as vote_instruction, CreateVoteAccountConfig},
        state::{VoteInit, VoteStateV4},
    },
    spl_single_pool::{
        id,
        instruction::{self as ixn, SinglePoolInstruction},
    },
    std::{
        net::TcpListener,
        process::{Child, Command, Stdio},
        sync::Arc,
        time::{Duration, Instant},
    },
    tempfile::{NamedTempFile, TempDir},
    tokio::time::sleep,
};

#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;

const SVSP_CLI: &str = "../../target/debug/spl-single-pool";

#[allow(dead_code)]
pub struct Env {
    pub rpc_client: Arc<RpcClient>,
    pub payer: Keypair,
    pub keypair_file_path: String,
    pub config_file_path: String,
    pub vote_account: Pubkey,

    // persist in struct so they dont scope out but callers dont need to make them
    validator: TestValidator,
    keypair_file: NamedTempFile,
    config_file: NamedTempFile,
}

#[allow(dead_code)]
struct TestValidator {
    child: Child,
    rpc_port: u16,
    ledger: TempDir,
}

impl TestValidator {
    fn rpc_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.rpc_port)
    }

    fn rpc_pubsub_url(&self) -> String {
        format!("ws://127.0.0.1:{}", self.rpc_port + 1)
    }
}

impl Drop for TestValidator {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn start_validator(mint: &Pubkey) -> TestValidator {
    let rpc_port = free_port();
    let faucet_port = free_port();
    let ledger = tempfile::tempdir().unwrap();

    let mut command = Command::new("solana-test-validator");
    command
        .args(["--ledger", ledger.path().to_str().unwrap()])
        .args(["--rpc-port", &rpc_port.to_string()])
        .args(["--faucet-port", &faucet_port.to_string()])
        .args(["--mint", &mint.to_string()])
        .args(["--slots-per-epoch", &MINIMUM_SLOTS_PER_EPOCH.to_string()])
        .args([
            "--upgradeable-program",
            "metaqbxxUerdq28cj1RbAWkYQm3ybzjb6a8bt518x1s",
            "../../program/tests/fixtures/mpl_token_metadata.so",
            &Pubkey::default().to_string(),
        ])
        .args([
            "--upgradeable-program",
            &id().to_string(),
            "../../target/deploy/spl_single_pool.so",
            &Pubkey::default().to_string(),
        ])
        .arg("--reset")
        .arg("--quiet")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(target_os = "linux")]
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command
        .spawn()
        .expect("failed to spawn `solana-test-validator` (is it on your PATH?)");

    let rpc_client = RpcClient::new_with_commitment(
        format!("http://127.0.0.1:{rpc_port}"),
        CommitmentConfig::confirmed(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while rpc_client
        .get_slot()
        .await
        .map(|slot| slot == 0)
        .unwrap_or(true)
    {
        assert!(
            Instant::now() < deadline,
            "solana-test-validator did not become ready within 10s \
             (did you build the program? `cargo build-sbf --manifest-path ../../program/Cargo.toml`)"
        );
        sleep(Duration::from_millis(250)).await;
    }

    TestValidator {
        child,
        rpc_port,
        ledger,
    }
}

async fn setup(initialize_pool: bool) -> Env {
    let payer = Keypair::new();
    let validator = start_validator(&payer.pubkey()).await;

    let rpc_client = Arc::new(RpcClient::new_with_commitment(
        validator.rpc_url(),
        CommitmentConfig::confirmed(),
    ));

    // write the payer to disk
    let keypair_file = NamedTempFile::new().unwrap();
    write_keypair_file(&payer, &keypair_file).unwrap();

    // write a full config file with our rpc and payer to disk
    let config_file = NamedTempFile::new().unwrap();
    let config_file_path = config_file.path().to_str().unwrap();
    let solana_config = SolanaConfig {
        json_rpc_url: validator.rpc_url(),
        websocket_url: validator.rpc_pubsub_url(),
        keypair_path: keypair_file.path().to_str().unwrap().to_string(),
        ..SolanaConfig::default()
    };
    solana_config.save(config_file_path).unwrap();

    // make vote and stake accounts
    let vote_account = if initialize_pool {
        create_pool(&rpc_client, &payer, config_file_path).await
    } else {
        create_vote_account(&rpc_client, &payer, &payer.pubkey()).await
    };

    Env {
        rpc_client,
        payer,
        keypair_file_path: keypair_file.path().to_str().unwrap().to_string(),
        config_file_path: config_file_path.to_string(),
        vote_account,
        validator,
        keypair_file,
        config_file,
    }
}

async fn wait_for_next_epoch(rpc_client: &RpcClient) -> Epoch {
    let current_epoch = rpc_client.get_epoch_info().await.unwrap().epoch;
    println!("current epoch {current_epoch}, advancing to next...");
    loop {
        let epoch_info = rpc_client.get_epoch_info().await.unwrap();
        if epoch_info.epoch > current_epoch && epoch_info.slot_index > 0 {
            return epoch_info.epoch;
        }

        sleep(Duration::from_millis(200)).await;
    }
}

async fn create_vote_account(
    rpc_client: &RpcClient,
    payer: &Keypair,
    withdrawer: &Pubkey,
) -> Pubkey {
    let validator = Keypair::new();
    let vote_account = Keypair::new();
    let voter = Keypair::new();

    let zero_rent = rpc_client
        .get_minimum_balance_for_rent_exemption(0)
        .await
        .unwrap();

    let vote_rent = rpc_client
        .get_minimum_balance_for_rent_exemption(VoteStateV4::size_of() * 2)
        .await
        .unwrap();

    let blockhash = rpc_client.get_latest_blockhash().await.unwrap();

    let mut instructions = vec![system_instruction::create_account(
        &payer.pubkey(),
        &validator.pubkey(),
        zero_rent,
        0,
        &system_program::id(),
    )];
    instructions.append(&mut vote_instruction::create_account_with_config(
        &payer.pubkey(),
        &vote_account.pubkey(),
        &VoteInit {
            node_pubkey: validator.pubkey(),
            authorized_voter: voter.pubkey(),
            authorized_withdrawer: *withdrawer,
            ..VoteInit::default()
        },
        vote_rent,
        CreateVoteAccountConfig {
            space: VoteStateV4::size_of() as u64,
            ..Default::default()
        },
    ));

    let mut transaction = Transaction::new_with_payer(&instructions, Some(&payer.pubkey()));

    transaction
        .try_partial_sign(&vec![payer], blockhash)
        .unwrap();
    transaction
        .try_partial_sign(&vec![&validator, &vote_account], blockhash)
        .unwrap();

    rpc_client
        .send_and_confirm_transaction(&transaction)
        .await
        .unwrap();

    vote_account.pubkey()
}

async fn create_pool(rpc_client: &RpcClient, payer: &Keypair, config_file_path: &str) -> Pubkey {
    let vote_account = create_vote_account(rpc_client, payer, &payer.pubkey()).await;
    let status = Command::new(SVSP_CLI)
        .args([
            "manage",
            "initialize",
            "-C",
            config_file_path,
            &vote_account.to_string(),
        ])
        .status()
        .unwrap();
    assert!(status.success());

    vote_account
}

async fn create_and_delegate_stake_account(
    rpc_client: &RpcClient,
    payer: &Keypair,
    vote_account: &Pubkey,
) -> Pubkey {
    let stake_account = Keypair::new();

    let stake_rent = rpc_client
        .get_minimum_balance_for_rent_exemption(StakeStateV2::size_of())
        .await
        .unwrap();
    let blockhash = rpc_client.get_latest_blockhash().await.unwrap();

    let mut transaction = Transaction::new_with_payer(
        &stake_instruction::create_account(
            &payer.pubkey(),
            &stake_account.pubkey(),
            &Authorized::auto(&payer.pubkey()),
            &Lockup::default(),
            stake_rent + LAMPORTS_PER_SOL,
        ),
        Some(&payer.pubkey()),
    );

    transaction
        .try_partial_sign(&vec![payer], blockhash)
        .unwrap();
    transaction
        .try_partial_sign(&vec![&stake_account], blockhash)
        .unwrap();

    rpc_client
        .send_and_confirm_transaction(&transaction)
        .await
        .unwrap();

    let mut transaction = Transaction::new_with_payer(
        &[stake_instruction::delegate_stake(
            &stake_account.pubkey(),
            &payer.pubkey(),
            vote_account,
        )],
        Some(&payer.pubkey()),
    );

    transaction.sign(&vec![payer], blockhash);

    rpc_client
        .send_and_confirm_transaction(&transaction)
        .await
        .unwrap();

    stake_account.pubkey()
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replenish_pool() {
    let env = setup(true).await;

    let status = Command::new(SVSP_CLI)
        .args([
            "manage",
            "replenish-pool",
            "-C",
            &env.config_file_path,
            "--vote-account",
            &env.vote_account.to_string(),
        ])
        .status()
        .unwrap();
    assert!(status.success());
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deposit() {
    let env = setup(true).await;

    let stake_account =
        create_and_delegate_stake_account(&env.rpc_client, &env.payer, &env.vote_account).await;

    wait_for_next_epoch(&env.rpc_client).await;

    let args = vec![
        "deposit".to_string(),
        "-C".to_string(),
        env.config_file_path,
        stake_account.to_string(),
        "--vote-account".to_string(),
        env.vote_account.to_string(),
    ];

    let status = Command::new(SVSP_CLI).args(&args).status().unwrap();
    assert!(status.success());
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn withdraw() {
    let env = setup(true).await;
    let stake_account =
        create_and_delegate_stake_account(&env.rpc_client, &env.payer, &env.vote_account).await;

    wait_for_next_epoch(&env.rpc_client).await;

    let status = Command::new(SVSP_CLI)
        .args([
            "deposit",
            "-C",
            &env.config_file_path,
            &stake_account.to_string(),
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let status = Command::new(SVSP_CLI)
        .args([
            "withdraw",
            "-C",
            &env.config_file_path,
            "--vote-account",
            &env.vote_account.to_string(),
            "ALL",
        ])
        .status()
        .unwrap();
    assert!(status.success());
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_metadata() {
    let env = setup(false).await;

    let status = Command::new(SVSP_CLI)
        .args([
            "manage",
            "initialize",
            "-C",
            &env.config_file_path,
            "--skip-metadata",
            &env.vote_account.to_string(),
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let status = Command::new(SVSP_CLI)
        .args([
            "manage",
            "create-token-metadata",
            "-C",
            &env.config_file_path,
            "--vote-account",
            &env.vote_account.to_string(),
        ])
        .status()
        .unwrap();
    assert!(status.success());
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_metadata() {
    let env = setup(true).await;

    let status = Command::new(SVSP_CLI)
        .args([
            "manage",
            "update-token-metadata",
            "-C",
            &env.config_file_path,
            "--vote-account",
            &env.vote_account.to_string(),
            "whatever",
            "idk",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    // testing this flag because the match is rather torturous
    let status = Command::new(SVSP_CLI)
        .args([
            "manage",
            "update-token-metadata",
            "-C",
            &env.config_file_path,
            "--vote-account",
            &env.vote_account.to_string(),
            "--authorized-withdrawer",
            &env.keypair_file_path,
            "something",
            "new",
        ])
        .status()
        .unwrap();
    assert!(status.success());
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn display() {
    let env = setup(true).await;

    let status = Command::new(SVSP_CLI)
        .args([
            "display",
            "-C",
            &env.config_file_path,
            "--vote-account",
            &env.vote_account.to_string(),
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let status = Command::new(SVSP_CLI)
        .args([
            "display",
            "-C",
            &env.config_file_path,
            "--vote-account",
            &env.vote_account.to_string(),
            "--verbose",
        ])
        .status()
        .unwrap();
    assert!(status.success());
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn display_all() {
    let env = setup(true).await;

    create_pool(&env.rpc_client, &env.payer, &env.config_file_path).await;
    create_pool(&env.rpc_client, &env.payer, &env.config_file_path).await;

    let output = Command::new(SVSP_CLI)
        .args(["display", "-C", &env.config_file_path, "--all"])
        .output()
        .unwrap();
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    let pools = stdout
        .lines()
        .filter(|line| line.starts_with("  Pool address:"))
        .count();
    assert_eq!(pools, 3);

    let output = Command::new(SVSP_CLI)
        .args(["display", "-C", &env.config_file_path, "--all", "--verbose"])
        .output()
        .unwrap();
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    let pools = stdout
        .lines()
        .filter(|line| line.starts_with("  Pool address:"))
        .count();
    assert_eq!(pools, 3);

    let stakes = stdout
        .lines()
        .filter(|line| line.starts_with("  Pool main stake account address:"))
        .count();
    assert_eq!(stakes, 3);
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_onramp() {
    let env = setup(false).await;

    let onramp_opcode = borsh::to_vec(&SinglePoolInstruction::InitializePoolOnRamp).unwrap();
    let instructions = ixn::initialize(
        &id(),
        &env.vote_account,
        &env.payer.pubkey(),
        &Rent::default(),
        LAMPORTS_PER_SOL,
    )
    .into_iter()
    .filter(|instruction| instruction.data != onramp_opcode)
    .collect::<Vec<_>>();

    let blockhash = env.rpc_client.get_latest_blockhash().await.unwrap();
    let transaction = Transaction::new_signed_with_payer(
        &instructions,
        Some(&env.payer.pubkey()),
        &[&env.payer],
        blockhash,
    );
    env.rpc_client
        .send_and_confirm_transaction(&transaction)
        .await
        .unwrap();

    let status = Command::new(SVSP_CLI)
        .args([
            "manage",
            "create-on-ramp",
            "-C",
            &env.config_file_path,
            "--vote-account",
            &env.vote_account.to_string(),
        ])
        .status()
        .unwrap();
    assert!(status.success());
}

#[serial]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deposit_sol() {
    let env = setup(true).await;

    wait_for_next_epoch(&env.rpc_client).await;

    // if the source wallet cannot sign, the default wallet must not pay instead
    let payer = env.payer.pubkey();
    let balance = env.rpc_client.get_balance(&payer).await.unwrap();
    let status = Command::new(SVSP_CLI)
        .args([
            "deposit-sol",
            "-C",
            &env.config_file_path,
            "--vote-account",
            &env.vote_account.to_string(),
            "--from",
            &Pubkey::new_unique().to_string(),
            "100",
        ])
        .status()
        .unwrap();
    assert_eq!(env.rpc_client.get_balance(&payer).await.unwrap(), balance);
    assert!(!status.success());

    let args = vec![
        "deposit-sol".to_string(),
        "-C".to_string(),
        env.config_file_path,
        "--vote-account".to_string(),
        env.vote_account.to_string(),
        "100".to_string(),
    ];

    let status = Command::new(SVSP_CLI).args(&args).status().unwrap();
    assert!(status.success());
}

#[test]
fn signer_errors_are_reported() {
    let keypair_file = NamedTempFile::new().unwrap();
    write_keypair_file(&Keypair::new(), &keypair_file).unwrap();
    let config_file = NamedTempFile::new().unwrap();
    let config_file_path = config_file.path().to_str().unwrap();
    let solana_config = SolanaConfig {
        // signers are loaded before any request is sent
        json_rpc_url: "http://127.0.0.1:1".to_string(),
        keypair_path: keypair_file.path().to_str().unwrap().to_string(),
        ..SolanaConfig::default()
    };
    solana_config.save(config_file_path).unwrap();

    let address = Pubkey::new_unique().to_string();
    for args in [
        vec!["deposit", &address, "--withdraw-authority"],
        vec!["withdraw", "ALL", "--pool", &address, "--token-authority"],
        vec![
            "manage",
            "update-token-metadata",
            "name",
            "symbol",
            "--pool",
            &address,
            "--authorized-withdrawer",
        ],
        vec!["deposit-sol", "100", "--pool", &address, "--from"],
    ] {
        // a plain address cannot sign
        let output = Command::new(SVSP_CLI)
            .args(&args)
            .args([&address, "-C", config_file_path])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(stderr.contains("missing signature"), "{args:?}: {stderr}");
    }
}
