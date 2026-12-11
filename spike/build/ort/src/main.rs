fn main() -> ort::Result<()> {
  let _environment = ort::init().with_telemetry(false).build()?;
  println!("{}", ort::info());
  Ok(())
}
