"""Run the portable S0b bundle using Docker and the host's CPU topology."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time
import uuid


BUNDLE = Path(__file__).resolve().parent
BUDGET_SECONDS = 45 * 60
CLEANUP_SECONDS = 25
PRE_PSI_MAX = 5
DURING_PSI_MAX = 15
PSI_WAIT_SECONDS = 10 * 60
MAX_ATTEMPTS = 4
MODELS = (("30m", "fp32"), ("30m", "int8"), ("310m", "fp32"), ("310m", "int8"))


class Deadline(Exception):
  pass


def sha256(path):
  digest = hashlib.sha256()
  with path.open("rb") as stream:
    for block in iter(lambda: stream.read(1024 * 1024), b""):
      digest.update(block)
  return digest.hexdigest()


def pressure():
  for line in Path("/proc/pressure/cpu").read_text().splitlines():
    category, *items = line.split()
    if category == "some":
      return float(dict(item.split("=") for item in items)["avg10"])
  raise ValueError("CPU PSI some avg10 unavailable")


def layouts(smoke):
  allowed = os.sched_getaffinity(0)
  topology = json.loads(subprocess.check_output(["lscpu", "-J", "-e=CPU,CORE,SOCKET,ONLINE"], text=True, timeout=10))
  cores = {}
  for row in topology["cpus"]:
    cpu = int(row["cpu"])
    if cpu in allowed and str(row["online"]).lower() in ("true", "yes"):
      cores.setdefault((int(row["socket"]), int(row["core"])), []).append(cpu)
  ordered = [sorted(cpus) for _, cpus in sorted(cores.items())]
  if smoke:
    cpus = [group[0] for group in ordered[:1]]
    if not cpus:
      raise ValueError("no usable CPU")
    return {label: cpus for label in ("ht4", "physical4", "ht8")}
  paired = [group for group in ordered if len(group) >= 2]
  if len(paired) < 4:
    raise ValueError("four visible physical cores with HT pairs required")
  return {
    "ht4": [cpu for group in paired[:2] for cpu in group[:2]],
    "physical4": [group[0] for group in paired[:4]],
    "ht8": [cpu for group in paired[:4] for cpu in group[:2]],
  }


def cpu():
  lines = Path("/proc/cpuinfo").read_text().splitlines()
  model = next(line.split(":", 1)[1].strip() for line in lines if line.startswith("model name"))
  flags = next(line.split(":", 1)[1].split() for line in lines if line.startswith("flags"))
  return {"model": model, "avx512_vnni": "avx512_vnni" in flags, "avx512f": "avx512f" in flags}


def schedule():
  first = [(size, precision, layout, 1) for size, precision in MODELS for layout in ("ht4", "physical4")]
  first.append(("310m", "int8", "ht8", 1))
  second = [
    (size, precision, layout, 2)
    for size, precision in MODELS
    if (size, precision) != ("310m", "fp32")
    for layout in ("ht4", "physical4")
  ]
  second.extend(("310m", "fp32", layout, 2) for layout in ("ht4", "physical4"))
  return first, second


class Runner:
  def __init__(self, output, deadline, smoke):
    self.deadline = deadline
    self.smoke = smoke
    self.output = output
    self.image = None
    self.owns_image = False
    self.current_container = None
    self.layouts = layouts(smoke)
    self.label = f"argus-s0b-{uuid.uuid4().hex[:16]}"

  def remaining(self):
    remaining = self.deadline - time.monotonic()
    if remaining <= 0:
      raise Deadline()
    return remaining

  def open_image(self, manifest):
    for name, expected in manifest["sha256"].items():
      self.remaining()
      if sha256(BUNDLE / name) != expected:
        raise ValueError("bundle asset checksum mismatch")
    self.image = manifest["image"]
    existing = subprocess.run(
      ["docker", "image", "inspect", self.image],
      stdout=subprocess.DEVNULL,
      stderr=subprocess.DEVNULL,
      timeout=min(10, self.remaining()),
    )
    if existing.returncode == 0:
      raise ValueError("bundle image tag already present")
    self.owns_image = True
    subprocess.run(
      ["docker", "load", "-i", str(BUNDLE / "image.tar.gz")],
      check=True,
      stdout=subprocess.DEVNULL,
      stderr=subprocess.DEVNULL,
      timeout=self.remaining(),
    )

  def wait_pressure(self):
    began = time.monotonic()
    at_start = pressure()
    value = at_start
    while not self.smoke and value > PRE_PSI_MAX:
      left = PSI_WAIT_SECONDS - (time.monotonic() - began)
      if left <= 0:
        break
      time.sleep(min(5, left, self.remaining()))
      value = pressure()
    return {
      "wait_s": time.monotonic() - began,
      "psi_avg10_before_wait": at_start,
      "psi_avg10_start": value,
      "psi_gate_reached": value <= PRE_PSI_MAX,
    }

  def run_container(self, operation, label, layout, size, precision, docs, queries, sample_psi=True):
    self.remaining()
    cpus = self.layouts[layout]
    cpuset = ",".join(map(str, cpus))
    self.current_container = f"{self.label}-{label}"
    command = [
      "docker",
      "run",
      "--rm",
      "--pull=never",
      "--network",
      "none",
      "--log-driver",
      "none",
      "--name",
      self.current_container,
      "--cpuset-cpus",
      cpuset,
      "--cpus",
      str(len(cpus)),
      "--mount",
      f"type=bind,src={BUNDLE},dst=/input,readonly",
      "--mount",
      f"type=bind,src={self.output},dst=/output",
      self.image,
      "taskset",
      "-c",
      cpuset,
      "python",
      "/bench/bench.py",
      operation,
      "--label",
      label,
      "--threads",
      str(len(cpus)),
      "--size",
      size,
      "--precision",
      precision,
      "--docs",
      str(docs),
      "--queries",
      str(queries),
    ]
    start = time.monotonic()
    samples = [pressure()] if sample_psi else []
    proc = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
      while True:
        try:
          code = proc.wait(timeout=min(2, self.remaining()))
        except subprocess.TimeoutExpired:
          if sample_psi:
            samples.append(pressure())
          continue
        if sample_psi:
          samples.append(pressure())
        self.current_container = None
        result = {"exit_code": code, "wall_s": time.monotonic() - start}
        if samples:
          result.update(psi_avg10_max=max(samples), psi_samples=len(samples))
        if code == 0:
          result["metrics"] = json.loads((self.output / f"{label}.json").read_text())
        return result
    except BaseException:
      proc.kill()
      proc.wait(timeout=3)
      raise

  def measure(self, item, previous):
    size, precision, layout, repetition = item
    label = f"{size}-{precision}-{layout}-r{repetition}"
    record = {"size": size, "precision": precision, "layout": layout, "repeat": repetition, "attempts": []}
    optional = item[:2] == ("310m", "fp32") and repetition == 2
    estimated = 1.25 * previous + 30 if previous is not None else 120
    for attempt in range(1, 2 if self.smoke else MAX_ATTEMPTS + 1):
      if optional and self.remaining() < estimated:
        record["omitted"] = "45-minute budget"
        break
      try:
        gate = self.wait_pressure()
        if optional and self.remaining() < estimated:
          record["omitted"] = "45-minute budget after PSI wait"
          break
        run = self.run_container(
          "benchmark", f"{label}-a{attempt}", layout, size, precision, 4 if self.smoke else 512, 2 if self.smoke else 40
        )
      except Deadline:
        record["omitted"] = "45-minute deadline"
        break
      run.update(gate)
      record["attempts"].append(run)
      if run["exit_code"] != 0:
        break
      record["selected_attempt"] = attempt
      if self.smoke or run["psi_avg10_max"] <= DURING_PSI_MAX:
        break
    if "selected_attempt" in record:
      selected = record["attempts"][record["selected_attempt"] - 1]
      record["contended"] = selected["psi_avg10_max"] > DURING_PSI_MAX
    return record

  def parity(self, report):
    docs, questions = (32, 2) if self.smoke else (256, 40)
    for precision in ("fp32", "int8"):
      label = f"current-{precision}"
      attempts = report["runs"][precision] = []
      for _ in range(1 if self.smoke else MAX_ATTEMPTS):
        gate = self.wait_pressure()
        result = self.run_container("vectors", label, "physical4", "310m", precision, docs, questions)
        result.update(gate)
        attempts.append(result)
        if result["exit_code"] != 0:
          return
        if result["psi_avg10_max"] <= DURING_PSI_MAX or self.smoke:
          break
    run = self.run_container("compare", "comparison", "physical4", "310m", "fp32", docs, questions, sample_psi=False)
    if run["exit_code"] == 0:
      report["cosine"] = run["metrics"]

  def close(self):
    clean = True
    if self.current_container:
      try:
        subprocess.run(
          ["docker", "rm", "-f", self.current_container],
          timeout=8,
          stdout=subprocess.DEVNULL,
          stderr=subprocess.DEVNULL,
          check=True,
        )
      except (subprocess.SubprocessError, OSError):
        clean = False
    if self.owns_image:
      try:
        subprocess.run(
          ["docker", "image", "rm", self.image],
          timeout=10,
          stdout=subprocess.DEVNULL,
          stderr=subprocess.DEVNULL,
          check=True,
        )
      except (subprocess.SubprocessError, OSError):
        clean = False
    return clean


def main():
  parser = argparse.ArgumentParser()
  parser.add_argument("--smoke", action="store_true", help="exercise each case on one local CPU with reduced inputs")
  args = parser.parse_args()
  signal.signal(signal.SIGTERM, signal.getsignal(signal.SIGINT))
  started = time.monotonic()
  transfer_preflight = max(0, time.time() - float(os.environ.get("ARGUS_S0B_STARTED_AT", time.time())))
  deadline = started + BUDGET_SECONDS - CLEANUP_SECONDS - transfer_preflight
  report = {
    "mode": "smoke" if args.smoke else "production",
    "benchmark": [],
    "budget_s": BUDGET_SECONDS,
    "status": "partial",
  }
  runner = None
  try:
    with tempfile.TemporaryDirectory(prefix="argus-s0b-") as output:
      try:

        def finish_at_deadline(*_):
          raise Deadline()

        signal.signal(signal.SIGALRM, finish_at_deadline)
        signal.setitimer(signal.ITIMER_REAL, max(0.001, deadline - time.monotonic()))
        runner = Runner(Path(output), deadline, args.smoke)
        report.update(cpu=cpu(), layouts=runner.layouts)
        manifest = json.loads((BUNDLE / "manifest.json").read_text())
        runner.open_image(manifest)
        report["inputs_sha256"] = manifest["sha256"]
        report["build_image_id"] = manifest["image_id"]
        report["reference_host"] = json.loads((BUNDLE / "reference/host.json").read_text())
        baseline = {}
        first, second = schedule()
        for group_number, group in enumerate((first, second)):
          if group_number == 1:
            report["parity"] = {"runs": {}}
            runner.parity(report["parity"])
          for item in group:
            record = runner.measure(item, baseline.get(item[:3]))
            report["benchmark"].append(record)
            if "selected_attempt" in record:
              baseline[item[:3]] = record["attempts"][record["selected_attempt"] - 1]["wall_s"]
        essential_missing = any(
          "selected_attempt" not in entry
          and not (
            entry["size"] == "310m" and entry["precision"] == "fp32" and entry["repeat"] == 2 and "omitted" in entry
          )
          for entry in report["benchmark"]
        )
        if not essential_missing and "cosine" in report["parity"]:
          report["status"] = "complete"
      finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        if runner:
          report["docker_cleanup_ok"] = runner.close()
  except (Deadline, subprocess.TimeoutExpired):
    report["stop_reason"] = "45-minute deadline"
  except KeyboardInterrupt:
    report["stop_reason"] = "interrupted"
  except (ValueError, OSError, KeyError, subprocess.SubprocessError) as error:
    report["stop_reason"] = type(error).__name__
  report["wall_s"] = time.monotonic() - started + transfer_preflight
  print(json.dumps(report, ensure_ascii=False, allow_nan=False))
  return int(report["status"] != "complete" or not report.get("docker_cleanup_ok"))


if __name__ == "__main__":
  raise SystemExit(main())
