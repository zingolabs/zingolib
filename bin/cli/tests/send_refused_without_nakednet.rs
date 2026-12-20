#![forbid(unsafe_code)]
#![allow(clippy::disallowed_methods)]
#![cfg(not(any(feature = "nakednet", feature = "nym")))]

use std::path::PathBuf;
use std::process::{Command, Stdio};

use zingolib::config::ChainType;
use zingolib::testutils::mock_indexer::{MockChain, MockNet};
use zingolib::testutils::test_vectors;

const FUNDING_ZATOSHIS: u64 = 100_000;
const PAYMENT_ZATOSHIS: u64 = 20_000;
const BLOCKS_AFTER_FUNDING: u32 = 5;

fn zingolib_cli_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_zingolib-cli"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_build_without_nakednet_and_without_nym_sends_nothing_to_its_indexer() {
    let chain = MockChain::with_activation_heights(ChainType::DEFAULT_REGTEST_NETWORK);
    let net = MockNet::launch_with(chain).await;
    let funding = net
        .funding_transaction(vec![(
            test_vectors::REG_O_ADDR_FROM_ABANDONART,
            FUNDING_ZATOSHIS,
            None,
        )])
        .await;
    {
        let mut chain = net.chain.write().await;
        chain.mine_block(vec![funding]);
        chain.mine_empty_blocks(BLOCKS_AFTER_FUNDING);
    }
    let wallet_dir = tempfile::tempdir().expect("the temporary directory is writable");

    let child = Command::new(zingolib_cli_binary())
        .arg("--chain")
        .arg("regtest")
        .arg("--server")
        .arg(net.indexer_uri().to_string())
        .arg("--online")
        .arg("--data-dir")
        .arg(wallet_dir.path())
        .arg("--seed")
        .arg(test_vectors::seeds::ABANDON_ART_SEED)
        .arg("--birthday")
        .arg(MockNet::DEFAULT_BIRTHDAY.to_string())
        .arg("--waitsync")
        .arg("quicksend")
        .arg(test_vectors::EXT_TADDR)
        .arg(PAYMENT_ZATOSHIS.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("cargo built the zingolib-cli binary for this test");
    let output = tokio::task::spawn_blocking(move || child.wait_with_output())
        .await
        .expect("the waiting task does not panic")
        .expect("the child was spawned with piped output");

    let received = net.chain.read().await.mempool_len();
    assert_eq!(
        received,
        0,
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success());
}
