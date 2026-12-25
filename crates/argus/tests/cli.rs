use std::process::Command;

#[test]
fn help_lists_all_commands_and_aliases() {
  let binary = env!("CARGO_BIN_EXE_argus");
  let output = Command::new(binary).arg("--help").output().unwrap();
  assert!(output.status.success());
  let help = String::from_utf8(output.stdout).unwrap();
  for command in ["serve", "ingest", "backfill", "pythia", "panoptes"] {
    assert!(help.contains(command), "help missing {command}");
  }
  for alias in ["pythia", "panoptes"] {
    assert!(
      Command::new(binary)
        .args([alias, "--help"])
        .status()
        .unwrap()
        .success()
    );
  }
}

/// One action at a time, and a rollback only with ingest stopped.
#[test]
fn mirror_takes_one_action_and_does_not_roll_back_beside_ingest() {
  let data = tempfile::tempdir().unwrap();
  let config = data.path().join("argus.toml");
  std::fs::write(&config, format!("data_dir = {:?}\n", data.path())).unwrap();
  let run = |arguments: &[&str]| {
    let output = Command::new(env!("CARGO_BIN_EXE_argus"))
      .arg("--config")
      .arg(&config)
      .arg("mirror")
      .args(arguments)
      // Nothing listens there.
      .env("ARGUS_OPENSEARCH_URL", "http://127.0.0.1:1")
      .output()
      .unwrap();
    let text = [output.stdout, output.stderr].concat();
    (
      output.status.success(),
      String::from_utf8_lossy(&text).into_owned(),
    )
  };
  assert!(!run(&[]).0);
  for other in ["--rebuild", "--reconcile", "--drop-previous"] {
    assert!(!run(&["--rollback", other]).0, "{other}");
  }
  assert!(run(&["--drop-previous"]).0);
  assert!(data.path().join("mirror-drop-previous").exists());

  let lock = std::fs::File::create(data.path().join(".ingest.lock")).unwrap();
  lock.lock().unwrap();
  let (done, text) = run(&["--rollback"]);
  assert!(!done && text.contains("ingest is running"), "{text}");
  drop(lock);
  let (done, text) = run(&["--rollback"]);
  assert!(!done && text.contains("open events.redb"), "{text}");
}
