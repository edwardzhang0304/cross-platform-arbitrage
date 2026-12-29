$ErrorActionPreference='Stop'
$Root=Join-Path $env:RUNNER_TEMP ('cpa-diagnostic-fixture-'+[guid]::NewGuid().ToString())
$ExtraId='p-'+('1'*32)
$ProfileIds=@('openai','anth',$ExtraId)
$Data=Join-Path $Root '中文路径\原账本 数据'
New-Item -ItemType Directory -Path $Data -Force | Out-Null
try {
  python (Join-Path $PSScriptRoot 'test-diagnostics-fixtures.py') $Data
  if ($LASTEXITCODE) { throw 'Synthetic diagnostic fixture creation failed' }
  $Before=@{}
  Get-ChildItem $Data -Recurse -File | ForEach-Object { $Before[$_.FullName]=(Get-FileHash $_.FullName -Algorithm SHA256).Hash }
  & powershell.exe -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'Read-Diagnostics.ps1') -Port 19999 -DataDirectory $Data -OutputDirectory $Root -Samples 1 -IntervalSeconds 0 -SkipNetwork
  if ($LASTEXITCODE) { throw 'Offline collector failed under Windows PowerShell 5.1' }
  $Zip=Get-ChildItem $Root -Filter 'CPA-Diagnostics-*.zip' | Select-Object -First 1
  Expand-Archive $Zip.FullName (Join-Path $Root 'report')
  $Text=Get-Content (Join-Path $Root 'report/report.json') -Raw -Encoding utf8
  $Report=$Text | ConvertFrom-Json
  if ($Report.ledgers.$ExtraId.entry_execution_stats.available -ne $false -or
      $null -ne $Report.ledgers.anth.entry_execution_stats) { throw 'Missing EXE must leave ledger evidence intact and stats unavailable' }
  if ($Text -match 'synthetic-credential|0xaaaaaaaa|private\.invalid|unexpected_secret|private_key|vault-secret|profile-secret') { throw 'Diagnostic leaked synthetic private content' }
  foreach ($Market in $ProfileIds) {
    $Ledger=$Report.ledgers.$Market
    if ($Ledger.snapshot.entry_high_water -ne 45 -or $Ledger.snapshot.rules.grid_spacing -ne 'capped_doubling' -or $Ledger.snapshot.rules.accumulation.interval_ms -ne 14400000) { throw 'Capped grid, held entry floor or four-hour interval missing' }
    if (!$Ledger.snapshot.automatic_entry_pause.active -or $Ledger.snapshot.automatic_entry_pause.cause -ne 'funding' -or $Ledger.snapshot.automatic_entry_pause.reason -ne 'synthetic entry pause') { throw 'Automatic entry pause evidence missing' }
    if ($Ledger.snapshot.entry_funding_wait.reason -ne 'synthetic funding wait' -or !$Ledger.snapshot.entry_funding_wait.retry_after_ms) { throw 'Local funding wait evidence missing' }
    if ($Ledger.snapshot.entry_margin_block.rejection -ne 'margin_not_allowed' -or !$Ledger.snapshot.entry_margin_block.order_ref) { throw 'Margin protection evidence missing' }
    if ($Ledger.market_transport.Count -ne 2 -or $Ledger.market_transport[1].reconnect_count -ne 9 -or $Ledger.market_transport[1].history[0].detail -notmatch 'L2 silent') { throw 'Offline transport diagnosis missing' }
    if ($Ledger.market_transport[1].last_ws_source_age_ms -ne 5000 -or $Ledger.market_transport[1].delayed_ws_books -ne 50 -or $Ledger.market_transport[1].rest_unusable_streak -ne 3) { throw 'Delayed quote and backoff diagnosis missing' }
    if ($Ledger.market_transport[0].last_error -notmatch 'lifetime_ms= 120115 pings= 4 pongs= 4 cause= read_timeout' -or $Ledger.market_transport[0].history[0].detail -notmatch 'lifetime_ms= 120115') { throw 'Lighter heartbeat and connection lifetime evidence was redacted' }
    if ($Ledger.market_alerts.schema -ne 2 -or $Ledger.market_alerts.evidence.unavailable_ms[0] -ne 50000 -or $Ledger.market_alerts.history[0].kind -ne 'delivered') { throw 'Market alert evidence/history missing' }
    if ($Ledger.one_time_notices.Count -ne 1 -or !$Ledger.one_time_notices[0].incident_ref -or !$Ledger.one_time_notices[0].delivered_ms -or $Ledger.one_time_notices[0].queued) { throw 'One-time notification receipt missing' }
    if (!$Ledger.readonly -or !$Ledger.available -or $Ledger.snapshot.held_groups -ne 7 -or $Ledger.snapshot.pending.first_filled -ne 700) { throw 'Offline snapshot extraction failed' }
    if ($Ledger.snapshot.ledger[0].venue -ne 'lighter' -or $Ledger.snapshot.ledger[1].venue -ne 'entropy') { throw 'Ledger venue mapping is incorrect' }
    if ($Ledger.snapshot.pending.entry_hedge_retry.attempt -ne 2 -or $Ledger.snapshot.pending.entry_hedge_retry.reason -notmatch 'hedge retry waiting') { throw 'Entry hedge retry diagnostics missing' }
    if ($Ledger.snapshot.pending.recovery_slippage_bps -ne 3 -or $Ledger.snapshot.pending.recovery_wait_reason -notmatch 'depth exceeds protected execution price') { throw 'Recovery price diagnostics were lost' }
    $Finished=if ($Market -eq $ExtraId) { 1 } else { 0 }
    $History=if ($Market -eq $ExtraId) { 38 } else { 0 }
    if ($Ledger.operation_events.events.Count -ne (2+$Finished) -or $Ledger.recent_events.events.Count -ne (4+$Finished+$History)) {
      # Only synthetic, already redaction-checked evidence is printed on CI failure.
      Write-Output ($Ledger | ConvertTo-Json -Depth 16)
      Write-Output ($Report.collection_problems | ConvertTo-Json)
      throw 'Historical pending event window failed'
    }
    $Recovery=$Ledger.recent_events.events[0].manual_recovery
    $Venue=if ($Market -eq $ExtraId) { 'lighter' } else { 'entropy' }
    if ($Ledger.recent_events.events[1].pending.minimum_recovery.venue -cne $Venue) { throw 'Incorrect minimum recovery venue' }
    if ($Recovery.previous_rollbacks -ne 3 -or $Recovery.accounts.Count -ne 2 -or $Recovery.accounts[0].position_units -ne -4900 -or $Recovery.accounts[1].open_orders -ne 0) { throw 'Manual recovery audit evidence missing' }
    if ($Ledger.snapshot.emergency_exit.order_count -ne 1 -or $Ledger.snapshot.emergency_exit.buffered_fill_count -ne 1) { throw 'Emergency progress missing from diagnostics' }
    if ($Ledger.snapshot.emergency_exit.account_retry.Count -ne 2 -or $Ledger.snapshot.emergency_exit.prior[0].lookup_retry.attempts -ne 5 -or $Ledger.snapshot.emergency_exit.orders[0].lookup_note -notmatch 'remaining=500 expected=200 observed=200') { throw 'Order reconciliation quantities or backoff evidence missing' }
    if ($Ledger.snapshot.emergency_exit.orders[0].request.order_ref -ne $Ledger.snapshot.emergency_exit.buffered_fills[0].order_ref) { throw 'Emergency order/fill linkage lost' }
    if ($Ledger.snapshot.reason -notmatch 'account worker request deadline exceeded') { throw 'Useful diagnostic cause was lost' }
    if ($Ledger.snapshot.pending.requests.first.order_ref -ne $Ledger.snapshot.fills_in_operation_window[0].order_ref) { throw 'Opaque order linkage was lost' }
  }
  if ($Report.profiles.Count -ne 3 -or $Report.ledgers.$ExtraId.snapshot.closed_groups -ne 99) { throw 'Offline same-market account discovery or isolation failed' }
  $LargeRules=$Report.ledgers.$ExtraId.snapshot.rules
  $Parallel=$Report.ledgers.$ExtraId.parallel_entry_events
  if ($Parallel.limit -ne 120 -or $Parallel.capped -or $Parallel.events.Count -ne 40 -or
      $Parallel.events[0].kind -cne 'parallel_entry_reconciled' -or $null -ne $Parallel.events[0].pending -or
      $Parallel.events[0].sequence -ne 42 -or $Parallel.events[0].sequence -ne $Parallel.events[1].sequence -or
      $Parallel.events[1].kind -cne 'parallel_entry_completion' -or $Report.ledgers.openai.parallel_entry_events.events.Count -ne 0 -or
      $null -ne $Report.ledgers.anth.parallel_entry_events -or $null -ne $Report.ledgers.openai.snapshot.pending.parallel_entry) {
    throw 'Parallel entry history missing or mixed across accounts'
  }
  $Pair=$Parallel.events[1].pending.parallel_entry
  if (($Pair.observed_ms - $Pair.started_ms) -ne 1000 -or ($Pair.completion_cutoff_ms - $Pair.started_ms) -ne 10000 -or
      $Pair.completion_terminal -isnot [bool] -or $Pair.completion_terminal -or
      $Pair.rollback -isnot [bool] -or $Pair.rollback -or $Pair.completion.order_ref -cnotmatch '^[a-f0-9]{20}$' -or
      $Pair.completion.venue -ne 'lighter' -or $Pair.completion.units -ne 700 -or $Pair.reason -cne 'checking completion [token omitted]' -or
      $Pair.completion.order_ref -cne $Report.ledgers.$ExtraId.operation_events.events[1].pending.parallel_entry.completion.order_ref) {
    throw 'Parallel entry evidence or redaction is incorrect'
  }
  $Timings=$Report.ledgers.$ExtraId.entry_timings
  $Latest=$Timings[0]
  $Late=$Timings[1]
  $Legacy=$Timings[2]
  if ($Timings.Count -ne 10 -or $Report.ledgers.openai.entry_timings.Count -ne 0 -or
      $null -ne $Report.ledgers.anth.entry_timings -or $Latest.sequence -ne 42 -or
      $Latest.start_seen -or $null -ne $Latest.first_response_ms -or $Latest.total_ms -ne 2000 -or
      !$Latest.completion_recorded -or $Latest.rollback -or $Latest.timing.completion_submit_ms -ne 430 -or
      $null -ne $Pair.timing.completion_submit_ms -or $Pair.timing.completion_window_ms -ne 3000 -or
      $Latest.timing.reserved_ms -ne 126 -or $Latest.timing.originals_confirmed_ms -ne 750 -or
      $Latest.timing.accounts_verified_ms -ne 1000 -or $Latest.timing.entropy.submit_ms -ne 310 -or
      $Latest.timing.lighter.submit_ms -ne 601 -or $Latest.timing.lighter.lookup_count -ne 1 -or
      $Latest.timing.lighter.lookup_ms -ne 139 -or $Latest.timing.lighter.preflight_ms -ne 10 -or
      $Latest.timing.lighter.send_ms -ne 52 -or $Latest.timing.lighter.orders_ms -ne 179 -or
      $Latest.timing.lighter.fills_ms -ne 82 -or $Latest.timing.entropy.accounts_ms -ne 217) {
    throw 'Final per-operation or per-venue timings missing, stale or misattributed'
  }
  if ($Late.sequence -ne 41 -or !$Late.start_seen -or $Late.first_response_ms -ne 3100 -or
      $Late.total_ms -ne 12000 -or $Late.timing.originals_confirmed_ms -ne 9760 -or
      $Late.timing.accounts_verified_ms -ne 10010 -or $null -eq $Late.timing.completion_window_ms -or
      $Late.timing.completion_window_ms -ne 0 -or $Late.timing.rollback_submit_ms -ne 440 -or
      $Late.completion_recorded -or !$Late.rollback -or $Late.no_completion_reason -cne '补差时间已过 [token omitted]' -or
      $null -ne $Late.timing.lighter.send_ms -or $null -ne $Late.timing.lighter.orders_ms -or
      $null -ne $Late.timing.entropy.preflight_ms -or $Legacy.sequence -ne 40 -or
      $Legacy.total_ms -ne 6700 -or $null -ne $Legacy.first_response_ms -or
      $null -ne $Legacy.timing -or $null -ne $Timings[3].total_ms) {
    throw 'Expired, incomplete or legacy entry timing was lost or invented'
  }
  if ($LargeRules.capital_multiplier -ne 10 -or $LargeRules.group_notional -ne '150' -or $LargeRules.leverage -ne 3 -or $LargeRules.max_loss_usdc -ne '300') { throw '50U account capital evidence missing' }
  if (@($Report.profiles | Where-Object { $_.id -eq $ExtraId })[0].capital_multiplier -ne 10) { throw 'Account capital tier lost from catalog' }
  foreach ($Path in $Before.Keys) { if ((Get-FileHash $Path -Algorithm SHA256).Hash -ne $Before[$Path]) { throw 'Read-only collector modified input' } }
  if (@(Get-ChildItem (Join-Path $Root 'report') -File).Count -ne 2) { throw 'Unexpected raw diagnostic attachments' }
  # Exercise the packaged command contract before the Rust binary is built.
  # The subsequent Windows smoke test uses the actual packaged EXE.
  $Tools=Join-Path $Root '诊断 工具'
  New-Item -ItemType Directory -Path $Tools | Out-Null
  foreach ($file in 'Read-Diagnostics.ps1','DiagnosticsSqlite.cs') { Copy-Item (Join-Path $PSScriptRoot $file) $Tools }
  $FixtureCollector=Join-Path $Tools 'Read-Diagnostics.ps1'
  $Stub=Join-Path $Tools 'Fixture.cs'
  @'
using System;
using System.IO;
class Fixture {
    public static int Main(string[] args) {
        if (args.Length != 3 || args[0] != "entry-stats" || args[1] != "--source" || !File.Exists(args[2])) return 2;
        string file = Path.GetFileName(args[2]);
        File.AppendAllText("calls.txt", file + Environment.NewLine);
        Console.Error.WriteLine("synthetic-credential");
        Console.WriteLine(File.ReadAllText(file + ".json"));
        return 0;
    }
}
'@ | Set-Content -LiteralPath $Stub -Encoding ascii
  $Compiler=Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
  $MockExe=Join-Path $Tools 'Cross-Platform-Arbitrage.exe'
  & $Compiler /nologo /target:exe "/out:$MockExe" $Stub
  if ($LASTEXITCODE) { throw 'Unable to compile diagnostic CLI fixture' }
  $Empty=@{started=1;samples=0;unfilled=0;pending=1;incomplete=0;first_pair_count=0;partial_pair_count=0;needs_completion_count=0;completion_filled_count=0;rollback_count=0
    first_pair_pct=$null;needs_completion_pct=$null;mean_unhedged_ms=$null;rollback_net_loss_u=$null;rollback_loss_per_100_u=$null}
  $Complete=@{started=7;samples=4;unfilled=1;pending=1;incomplete=1;first_pair_count=2;partial_pair_count=1;needs_completion_count=2;completion_filled_count=1;rollback_count=1
    first_pair_pct='50.00';needs_completion_pct='50.00';mean_unhedged_ms='512.25';rollback_net_loss_u='-0.05000000';rollback_loss_per_100_u='-1.25000000';unexpected_secret='synthetic-credential'}
  $Reply=Join-Path $Tools 'inventory.sqlite.json'
  @{available=$true;sequential=$Empty;parallel=$Complete;unclassified=3;unexpected_secret='synthetic-credential'} | ConvertTo-Json | Set-Content -LiteralPath $Reply -Encoding ascii
  @{available=$true;sequential=$Complete;parallel=$Empty;unclassified=0} | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $Tools 'live.sqlite.json') -Encoding ascii
  $OnlineOutput=Join-Path $Root 'online-output'
  New-Item -ItemType Directory -Path $OnlineOutput | Out-Null
  $Server=Start-Process -FilePath (Get-Command python).Source -ArgumentList @(('"{0}"' -f (Join-Path $PSScriptRoot 'test-diagnostics-fixtures.py')),('"{0}"' -f $Data),'--serve') -PassThru
  try {
    for ($i=0; $i -lt 50 -and !(Test-Path (Join-Path $Data 'server-ready')); $i++) { Start-Sleep -Milliseconds 100 }
    if (!(Test-Path (Join-Path $Data 'server-ready'))) { throw 'Synthetic API failed to bind' }
    & powershell.exe -NoProfile -ExecutionPolicy Bypass -File $FixtureCollector -Port 19998 -DataDirectory $Data -OutputDirectory $OnlineOutput -Samples 1 -IntervalSeconds 0 -SkipNetwork
    if ($LASTEXITCODE) { throw 'Loaded-account collector failed' }
    $OnlineZip=Get-ChildItem $OnlineOutput -Filter '*.zip' | Select-Object -First 1
    Expand-Archive $OnlineZip.FullName (Join-Path $OnlineOutput 'report')
    $OnlineText=Get-Content (Join-Path $OnlineOutput 'report/report.json') -Raw -Encoding utf8
    if ($OnlineText -match 'synthetic-credential|0xaaaaaaaa|private\.invalid|unexpected_secret|private_key') { throw 'Live API redaction failed' }
    $OnlineReport=$OnlineText | ConvertFrom-Json
    if ($OnlineReport.health.entropy_info.market_recovery_limit -ne 120 -or $OnlineReport.health.entropy_info.market_recovery_weight -ne 100) { throw 'Market recovery sub-budget diagnosis missing' }
    if ($OnlineReport.health.entropy_info.limit -ne 900 -or $OnlineReport.health.entropy_info.local_deferrals -ne 7) { throw 'Info limiter diagnostics were lost' }
    if ($OnlineReport.observations.Count -ne 3 -or $OnlineReport.health.shared_market_feeds[0].consumers -ne 2) { throw 'Online multi-account discovery or shared feed diagnostics failed' }
    $Extra=$OnlineReport.observations | Where-Object { $_.profile_id -eq $ExtraId }
    if ($Extra.manual_diagnostic.stage -cne 'submit' -or $Extra.manual_diagnostic.accepted -ne $false -or
        $Extra.manual_diagnostic.reason -cne 'reprice' -or !$Extra.manual_diagnostic.at_ms) { throw 'Missing manual request diagnostic' }
    $Entry=$Extra.recovery_policy.openai_entry
    if ($Entry.dispatch -cne 'parallel_ioc' -or $Entry.completion_attempts -ne 1 -or
        $Entry.original_window_ms -ne 5000 -or $Entry.completion_window_ms -ne 3000 -or
        $Entry.total_window_ms -ne 10000 -or $Entry.completion_slippage_bps -ne 5 -or
        $Entry.spread_concession -ne '1' -or $Entry.spread_floor -ne '5') { throw 'Parallel entry policy missing from diagnostics' }
    if ($Extra.market -ne 'openai' -or $Extra.snapshot.closed_groups -ne 99) { throw 'Same-market account observation mixed up' }
    $Summary=Get-Content (Join-Path $OnlineOutput 'report/说明.txt') -Raw -Encoding utf8
    if ($OnlineReport.tool_version -ne 'rc64' -or $Summary -match 'synthetic-credential|unexpected_secret|private_key') { throw 'Unexpected collector version or summary leak' }
    foreach ($marker in '最近同时发单耗时','原单确认 9760','首次持仓核对 10010','首轮返回 3100',
      'Lighter  原单提交含首查 601','Entropy  原单提交含首查 310','后续查单 1 次共 139',
      '可用补差窗口 3000，补差提交 430','可用补差窗口 0，补差提交 —，回滚提交 440',
      '未补差原因 补差时间已过','未取得起始事件') {
      if (!$Summary.Contains($marker)) { throw "Missing entry timing summary: $marker" }
    }
    $Stats=$OnlineReport.ledgers.$ExtraId.entry_execution_stats
    if (!$Stats.available -or $Stats.unclassified -ne 3 -or $Stats.sequential.samples -ne 0 -or
        $null -ne $Stats.sequential.first_pair_pct -or $Stats.parallel.samples -ne 4 -or
        $Stats.parallel.needs_completion_count -ne 2 -or $Stats.parallel.completion_filled_count -ne 1 -or
        $Stats.parallel.rollback_loss_per_100_u -cne '-1.25000000' -or
        $OnlineReport.ledgers.openai.entry_execution_stats.sequential.samples -ne 4 -or
        $null -ne $OnlineReport.ledgers.anth.entry_execution_stats -or
        @(Get-Content -LiteralPath (Join-Path $Tools 'calls.txt')).Count -ne 2) { throw 'Entry stats lost or mixed accounts or dispatch modes' }
    foreach ($marker in '先后发单','同时发单','暂无有效样本','首轮配对成功率 50.00%','需补单比例 50.00%','实际补腿有成交 1 次','平均单边持仓 512.25 毫秒','回滚净损失 -1.25 U','无法归类 3 次') {
      if (!$Summary.Contains($marker)) { throw "Missing entry stats summary: $marker" }
    }
    $Pullback=$Extra.pullback_diagnostics
    $Current=$Pullback.current
    if ($Current.peak -cne '46.01' -or $Current.high_8h -cne '46.01' -or $Current.at_ms-$Current.peak_at_ms -ne 7000 -or
        $Current.last_filled_peak -cne '41' -or $Current.next_peak_min -cne '46' -or $Current.direction -ne 'lighter_short' -or $Current.trend -ne 'sideways' -or
        $Current.spread -cne '44.88888888888888888888888888' -or $Current.protected_spread -cne '44.58' -or
        $Current.pullback -cne '1.12111111111111111111111112' -or $Current.required_pullback -cne '1' -or
        $Current.at_ms-$Current.confirmation_started_ms -ne 1500 -or $Current.confirmed_ms -ne 1500 -or $Current.required_ms -ne 3000 -or
        $Current.reason_code -ne 'confirming' -or $Current.reason -ne '回落达标，正在连续确认') { throw 'Missing pullback peak, spread or confirmation evidence' }
    if ($Pullback.last_interruption.reason_code -ne 'depth' -or $Pullback.last_interruption.confirmed_ms -ne 2000 -or
        $null -ne $Pullback.last_interruption.spread -or $Pullback.last_confirmed.confirmed_ms -ne 3000 -or
        $Pullback.last_confirmed.peak -cne '41' -or $null -ne $Pullback.last_confirmed.last_filled_peak) {
      throw ('Lost synthetic pullback history: '+($Pullback | ConvertTo-Json -Depth 4 -Compress))
    }
    if (!$Summary.Contains('最近确认（确认时间）') -or !$Summary.Contains('峰值 41.00 U，回落 1.00 U，确认 3/3 秒，已完成确认') -or
        !$Summary.Contains('峰值 46.01 U，回落 1.12 U，确认 1.5/3 秒，回落达标，正在连续确认') -or
        !$Summary.Contains('最近中断') -or !$Summary.Contains('回落 —，确认 2/3 秒，本组可成交深度不足')) { throw 'Pullback summary missing or misleading' }
    foreach ($Observation in $OnlineReport.observations) {
      if ($Observation.profile_id -ne $ExtraId -and $null -ne $Observation.pullback_diagnostics) { throw 'Legacy or unloaded account received pullback evidence' }
      if ($Observation.profile_id -eq 'anth') {
        if (!$Observation.available -or $Observation.loaded -or $Observation.flags -notcontains 'ACCOUNT_NOT_LOADED') { throw 'Unloaded account state was lost' }
        if ($Observation.startup_failure.operation -ne 'launch' -or $Observation.startup_failure.issue.stage -ne 'entropy_contract' -or $Observation.startup_failure.issue.code -ne 'margin_mode_unsupported') { throw 'Unloaded startup cause was lost' }
        if ($Observation.startup_failure.issue.message -notmatch 'margin mode unsupported') { throw 'Safe startup explanation missing' }
        if (!$OnlineReport.ledgers.anth.available -or $OnlineReport.ledgers.anth.snapshot.pending.first_filled -ne 700) { throw 'Unloaded account historical ledger evidence lost' }
        continue
      }
      if ($Observation.snapshot.resume_after_recovery -ne $true) { throw 'Exit recovery intent missing from diagnostics' }
      if ($Observation.accounts[0].entry_margin.collateral -ne '0.1' -or $Observation.accounts[0].entry_margin.reported_available -ne '28' -or $Observation.flags -notcontains 'ENTRY_MARGIN_PROTECTION') { throw 'Raw entry margin evidence missing' }
      if ($Observation.risk_valuation.estimated_total_pnl -ne '-12.5' -or $Observation.risk_valuation.depth_complete -or $Observation.risk_valuation.unseen_exit_units[1] -ne 400 -or $Observation.flags -notcontains 'RISK_VALUATION_THIN_DEPTH') { throw 'Thin-depth risk valuation diagnostics missing' }
      if ($Observation.books[0].bid_levels -ne 1 -or $Observation.books[0].bid_units -ne 100 -or $Observation.books[1].ask_units -ne 200) { throw 'Visible depth totals missing' }
      if ($Observation.market_transport[1].source -ne 'rest' -or $Observation.market_transport[1].rest_books -ne 60 -or $Observation.market_transport[1].last_error -notmatch 'connect/TLS failed') { throw 'Online transport diagnosis missing' }
      if ($Observation.profit_accounting.lots.Count -ne 1 -or $Observation.profit_accounting.lots[0].take_profit_contraction -ne '5' -or $Observation.profit_accounting.lots[0].exit_spread_ceiling -ne '45') { throw 'Per-group profit decay diagnosis missing' }
      if ($Observation.market_transport[0].last_error -notmatch 'pings= 4 pongs= 4 cause= read_timeout') { throw 'Online Lighter heartbeat evidence missing' }
      if (!$Observation.available -or !$Observation.loaded -or $Observation.snapshot.held_groups -ne 7 -or $Observation.accounts.Count -ne 2) { throw 'Loaded-account API extraction failed' }
      if ($Observation.flags -notcontains 'PENDING_OPERATION' -or $Observation.flags -match 'LEDGER_MISMATCH') { throw 'Pending ledger attribution is incorrect' }
      if ($Observation.snapshot.pending.requests.first.order_ref -ne $Observation.snapshot.fills_in_operation_window[0].order_ref) { throw 'Live API order linkage was lost' }
    }
    # A live rc44 host lists only the retained ID. An untouched three-profile
    # catalog on disk must not reintroduce retired accounts in online reports.
    $SingleOutput=Join-Path $Root 'single-output'
    New-Item -ItemType Directory -Path $SingleOutput | Out-Null
    New-Item -ItemType File -Path (Join-Path $Data 'single-profile') | Out-Null
    $Complete.first_pair_pct='synthetic-credential'
    @{available=$true;sequential=$Empty;parallel=$Complete;unclassified=0} | ConvertTo-Json | Set-Content -LiteralPath $Reply -Encoding ascii
    & powershell.exe -NoProfile -ExecutionPolicy Bypass -File $FixtureCollector -Port 19998 -DataDirectory $Data -OutputDirectory $SingleOutput -Samples 1 -IntervalSeconds 0 -SkipNetwork
    if ($LASTEXITCODE) { throw 'Single-account collector failed' }
    $SingleZip=Get-ChildItem $SingleOutput -Filter '*.zip' | Select-Object -First 1
    Expand-Archive $SingleZip.FullName (Join-Path $SingleOutput 'report')
    $SingleText=Get-Content (Join-Path $SingleOutput 'report/report.json') -Raw -Encoding utf8
    $Single=$SingleText | ConvertFrom-Json
    $SingleSummary=Get-Content (Join-Path $SingleOutput 'report/说明.txt') -Raw -Encoding utf8
    if ($Single.ledgers.$ExtraId.entry_execution_stats.available -ne $false -or !$SingleSummary.Contains('统计不可用')) { throw 'Invalid stats must fail closed' }
    $FirstPeak=$Single.observations[0].pullback_diagnostics
    if (($SingleText+$SingleSummary) -match 'synthetic-credential|unexpected_secret|private_key' -or
        $null -ne $FirstPeak.current.peak -or $null -ne $FirstPeak.current.pullback -or $null -ne $FirstPeak.current.confirmation_started_ms -or
        $null -ne $FirstPeak.last_interruption -or $null -ne $FirstPeak.last_confirmed -or
        $FirstPeak.current.reason_code -ne 'waiting_for_new_eight_hour_high' -or
        !$SingleSummary.Contains('峰值 —，回落 —，确认 0/3 秒，等待新高') -or $SingleSummary.Contains('最近中断')) { throw 'Invalid or absent pullback values were not handled safely' }
    if (!$Single.health.single_openai -or $Single.profiles.Count -ne 1 -or $Single.profiles[0].id -cne $ExtraId -or $Single.profiles[0].label -cne 'OPENAI 账户' -or
        $Single.observations.Count -ne 1 -or $Single.observations[0].profile_id -cne $ExtraId -or !$Single.observations[0].loaded -or
        $Single.ledgers.$ExtraId.snapshot.closed_groups -ne 99 -or $Single.ledgers.openai -or $Single.ledgers.anth) {
      throw 'Single OPENAI diagnostics either lost the active account or included retired accounts'
    }
  } finally { if (!$Server.HasExited) { Stop-Process -Id $Server.Id -Force } }
  $LockedOutput=Join-Path $Root 'locked-output'
  New-Item -ItemType Directory -Path $LockedOutput | Out-Null
  $Lock=Start-Process -FilePath (Get-Command python).Source -ArgumentList @(('"{0}"' -f (Join-Path $PSScriptRoot 'test-diagnostics-fixtures.py')),('"{0}"' -f $Data),'--hold-lock') -PassThru
  try {
    for ($i=0; $i -lt 50 -and !(Test-Path (Join-Path $Data 'lock-ready')); $i++) { Start-Sleep -Milliseconds 100 }
    if (!(Test-Path (Join-Path $Data 'lock-ready'))) { throw 'Synthetic exclusive lock failed' }
    $Watch=[Diagnostics.Stopwatch]::StartNew()
    & powershell.exe -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'Read-Diagnostics.ps1') -Port 19999 -DataDirectory $Data -OutputDirectory $LockedOutput -Samples 1 -IntervalSeconds 0 -SkipNetwork
    if ($LASTEXITCODE -or $Watch.Elapsed.TotalSeconds -gt 60) { throw 'Collector did not finish with bounded locked-ledger errors' }
    $LockedZip=Get-ChildItem $LockedOutput -Filter '*.zip' | Select-Object -First 1
    Expand-Archive $LockedZip.FullName (Join-Path $LockedOutput 'report')
    $LockedReport=Get-Content (Join-Path $LockedOutput 'report/report.json') -Raw -Encoding utf8 | ConvertFrom-Json
    foreach ($Market in $ProfileIds) {
      if ($null -ne $LockedReport.ledgers.$Market.snapshot -or !$LockedReport.ledgers.$Market.error) { throw 'Locked ledger was mistaken for a valid snapshot' }
    }
  } finally { if (!$Lock.HasExited) { Stop-Process -Id $Lock.Id -Force } }
  Write-Output 'PASS: Windows PowerShell 5.1 offline diagnostics, Unicode path, bounded historical evidence, redaction and unchanged input files.'
} finally { Remove-Item -LiteralPath $Root -Recurse -Force }
