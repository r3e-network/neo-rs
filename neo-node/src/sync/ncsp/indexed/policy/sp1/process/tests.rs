use super::*;

const MODE: &str = "NEO_RS_TEST_NCSP_VERIFIER_MODE";

#[test]
fn verifier_child() {
    let Ok(mode) = std::env::var(MODE) else {
        return;
    };
    for key in [
        "NEO_NCSP_ML_DSA_PUBKEY",
        "NEO_CONFIG",
        "NEO_NCSP_STATE_ROOT_RPC",
        "PATH",
    ] {
        assert!(std::env::var_os(key).is_none());
    }
    match mode.as_str() {
        "oversized" => println!("{}", "x".repeat(MAX_OUTPUT as usize + 1)),
        "timeout" => std::thread::sleep(Duration::from_secs(30)),
        "exit" => std::process::exit(7),
        "ok" => println!("isolated child ready"),
        _ => panic!("unknown child test"),
    }
}

#[test]
fn child_has_no_node_environment_and_obeys_output_exit_and_time_limits() {
    let verifier = Verifier {
        work: tempfile::tempdir().unwrap(),
        binary: std::env::current_exe().unwrap(),
    };
    let check = |mode: &str, timeout: Duration| {
        let mut cmd = verifier.command();
        cmd.args([
            "--exact",
            &format!(
                "{}::verifier_child",
                module_path!().split_once("::").unwrap().1
            ),
            "--nocapture",
        ])
        .env(MODE, mode);
        run(cmd, timeout)
    };
    let normal = Duration::from_secs(20);
    let out = check("ok", normal).unwrap();
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains("isolated child ready")
    );
    for (mode, expected) in [
        ("exit", "verification failed"),
        ("oversized", "64 KiB"),
        ("timeout", "deadline"),
    ] {
        let timeout = if mode == "timeout" {
            Duration::from_millis(250)
        } else {
            normal
        };
        let error = check(mode, timeout).unwrap_err();
        assert!(error.to_string().contains(expected), "{mode}: {error:#}");
    }
}

#[test]
fn only_the_exact_verifier_copy_is_used() {
    let dir = tempfile::tempdir().unwrap();
    let host = dir.path().join("host");
    std::fs::write(&host, b"approved").unwrap();
    assert!(Verifier::stage(&host, "pinned", &"00".repeat(32)).is_err());
    let hash = Hex::encode(Sha256::digest(b"approved"));
    let pinned = Verifier::stage(&host, "pinned", &hash).unwrap();
    std::fs::write(&host, b"updated").unwrap();
    assert_eq!(std::fs::read(pinned.binary).unwrap(), b"approved");
}
