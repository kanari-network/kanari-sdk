param(
  [int]$Iterations = 20
)
$ErrorActionPreference = "Stop"
Write-Host "Crash/recovery campaign: running restart/recovery tests $Iterations iterations"
for ($i = 1; $i -le $Iterations; $i++) {
  Write-Host "== iteration $i/$Iterations =="
  cargo test -p kanari-core --lib restart_recovers_checkpoint_metadata_from_durable_commit_marker -- --nocapture
  if ($LASTEXITCODE -ne 0) { throw "restart marker recovery test failed at iteration $i" }
  cargo test -p kanari-core --lib restarted_engine_preserves_replay_protection_and_multi_checkpoint_progress -- --nocapture
  if ($LASTEXITCODE -ne 0) { throw "restart replay-protection test failed at iteration $i" }
}
Write-Host "Crash/recovery campaign PASS"
