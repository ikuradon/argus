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
