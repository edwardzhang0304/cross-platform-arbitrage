param([Parameter(Mandatory=$true)][string]$Exe)
$ErrorActionPreference = 'Stop'
function Assert-OpenaiEntryPolicy($Entry) {
  if ($Entry.dispatch -cne 'parallel_ioc' -or $Entry.completion_attempts -ne 1 -or
      $Entry.original_window_ms -ne 5000 -or $Entry.completion_window_ms -ne 3000 -or
      $Entry.total_window_ms -ne 10000 -or $Entry.completion_slippage_bps -ne 5 -or
      $Entry.spread_concession -ne '1' -or $Entry.spread_floor -ne '5') {
    throw 'Parallel entry policy is missing or incorrect'
  }
}
$Root = Join-Path $env:RUNNER_TEMP ('openai-smoke-' + [guid]::NewGuid().ToString())
New-Item -ItemType Directory -Path $Root | Out-Null
$Port = 18884
$Base = "http://127.0.0.1:$Port"
$Process = Start-Process -FilePath (Resolve-Path $Exe) -ArgumentList @('--no-browser','--port',"$Port",'--data-dir',('"{0}"' -f $Root)) -PassThru
try {
  $Health = $null
  for ($i=0; $i -lt 60; $i++) {
    Start-Sleep -Milliseconds 250
    if ($Process.HasExited) { throw 'EXE exited during startup' }
    try { $Health = Invoke-RestMethod "$Base/health"; break } catch {}
  }
  if (!$Health -or $Health.application -ne 'openai-paired-trader' -or !$Health.sleep_prevention) { throw 'Health / power guard failed' }
  $Build = Get-Content (Join-Path (Split-Path $Exe) 'build-info.json') -Raw | ConvertFrom-Json
  foreach ($Key in @('source_commit','strategy_core_sha256','runtime','version')) {
    if ($Health.build.$Key -ne $Build.$Key) { throw "Running binary $Key differs from package" }
  }
  $EntryTemplate=Get-Content (Join-Path (Split-Path $Exe) 'config-templates/strategy.example.json') -Raw | ConvertFrom-Json
  $AnthTemplate=Get-Content (Join-Path (Split-Path $Exe) 'config-templates/strategy.anth.example.json') -Raw | ConvertFrom-Json
  if ($EntryTemplate.moving_spread -isnot [bool] -or !$EntryTemplate.moving_spread -or $AnthTemplate.moving_spread) { throw 'Moving spread must be enabled for OPENAI only' }
  if ($EntryTemplate.entry_confirmation_ms -ne 3000 -or $AnthTemplate.entry_confirmation_ms -ne 5000) { throw 'Entry confirmation templates are incorrect' }
  if ($EntryTemplate.entry_slippage_bps -ne 4 -or $EntryTemplate.execution_slippage_bps -ne 1 -or $AnthTemplate.execution_slippage_bps -ne 1 -or $null -ne $AnthTemplate.entry_slippage_bps) { throw 'Entry/close slippage templates are incorrect' }
  $ChartScript=(Invoke-WebRequest "$Base/assets/openai-market-visuals.js").Content
  if ($ChartScript.Contains('行情缺失或过期，价差暂停更新')) { throw 'Removed candle warning is still in the binary' }
  if (!(Invoke-WebRequest "$Base/assets/glass-ui.js").Content.Contains('accountForDisplay')) { throw 'Fresh balance rendering is missing' }
  $Status = (Invoke-RestMethod "$Base/api/openai-inventory").data
  if ($Status.vault_unlocked -or $Status.configured -or $Status.view) { throw 'Clean package contains account state' }
  if ($Status.residual_recovery_version -ne 8) { throw 'Residual recovery version is incorrect' }
  $Policy=$Status.recovery_policy
  Assert-OpenaiEntryPolicy $Policy.openai_entry
  if ($Policy.lighter_parallel_close -ne 'order_vwap_single_topup_then_reduce') { throw 'Lighter market recovery policy is missing' }
  if ($Policy.openai_trailing_exit.dispatch -ne 'parallel_ioc' -or $Policy.openai_trailing_exit.repair -ne 'verified_position_gap_only') { throw 'Parallel profit exit policy is missing' }
  if ($Policy.close_alignment -ne 'remaining_original_close_budget' -or $Policy.minimum_order_failure -ne 'verified_single_topup_then_reduce') { throw 'Minimum-size recovery policy is incorrect' }
  if ($Policy.retry_interval_ms -ne 3000 -or $Policy.initial_slippage_bps -ne 2 -or $Policy.step_slippage_bps -ne 1 -or $Policy.max_slippage_bps -ne 5 -or $Policy.unknown_order_action -ne 'lookup_only') { throw 'Recovery policy is incorrect' }
  # Add a second OPENAI slot, without credentials or any trading/network bootstrap.
  $List=(Invoke-RestMethod "$Base/api/accounts").data
  if ($List.profiles.Count -ne 2 -or $List.csrf -eq $Status.csrf) { throw 'Management identity is not independent' }
  $Create=@{id=[guid]::NewGuid().ToString();confirmation='CREATE_ACCOUNT_PROFILE';market='openai';label='OPENAI second';capital_multiplier=10} | ConvertTo-Json -Compress
  $Denied=Invoke-RestMethod "$Base/api/accounts" -Method Post -ContentType 'application/json' -Headers @{'X-Inventory-Token'=$Status.csrf} -Body $Create
  if ($Denied.ok) { throw 'Trading token created an account' }
  $ManagementHeaders=@{'X-Inventory-Token'=$List.csrf}
  $Added=Invoke-RestMethod "$Base/api/accounts" -Method Post -ContentType 'application/json' -Headers $ManagementHeaders -Body $Create
  if (!$Added.ok) { throw 'Could not add account profile' }
  $ExtraProfile=$Added.data.profile
  $Again=Invoke-RestMethod "$Base/api/accounts" -Method Post -ContentType 'application/json' -Headers $ManagementHeaders -Body $Create
  if (!$Again.ok -or $Again.data.profile.id -ne $ExtraProfile.id -or (Invoke-RestMethod "$Base/api/accounts").data.profiles.Count -ne 3) { throw 'Creation is not idempotent' }
  $Extra=(Invoke-RestMethod "$Base$($ExtraProfile.inventory_api)").data
  if ($Extra.profile.id -ne $ExtraProfile.id -or $Extra.profile.market -ne 'openai' -or $Extra.profile.capital_multiplier -ne 10 -or $Extra.configured -or $Extra.view -or $Extra.vault_unlocked -or $Extra.csrf -eq $Status.csrf) { throw 'Second OPENAI state is not isolated' }
  foreach ($Pair in @(@($Status,$Extra),@($Extra,$Status))) {
    foreach ($Command in @('start','stop','close_all','lock','quit','confirm_rollback_recovery','resume_protected_exits','save_credentials','save_notifications','manual_preview','manual_entry')) {
      $Body=@{command=$Command;id=[guid]::NewGuid().ToString();confirmation='CLOSE_ALL_POSITIONS'} | ConvertTo-Json -Compress
      $Cross=Invoke-RestMethod "$Base$($Pair[1].profile.control_api)" -Method Post -ContentType 'application/json' -Headers @{'X-Inventory-Token'=$Pair[0].csrf} -Body $Body
      if ($Cross.ok) { throw "Same-market foreign token accepted for $Command" }
    }
  }
  $ExtraPage=(Invoke-WebRequest "$Base$($ExtraProfile.control_path)").Content
  if (!$ExtraPage.Contains($ExtraProfile.control_api) -or !$ExtraPage.Contains(('START_'+$ExtraProfile.id.ToUpperInvariant()+'_LIVE_STRATEGY')) -or $ExtraPage.Contains("fetch('/api/portable'")) { throw 'New account controls target wrong slot' }
  $ExtraMonitor=(Invoke-WebRequest "$Base$($ExtraProfile.monitor_path)").Content
  if (!$ExtraMonitor.Contains($ExtraProfile.inventory_api) -or !$ExtraMonitor.Contains('quantityDecimals":4')) { throw 'New account monitor target or quantity scale incorrect' }
  # Inspect the selected profile, not just the list of available accounts.
  $Selected=[regex]::Match($ExtraMonitor,'window\.InventoryProfile=(\{.*?\});').Groups[1].Value | ConvertFrom-Json
  if ($Selected.id -cne $ExtraProfile.id -or $Selected.control_api -cne $ExtraProfile.control_api) { throw 'Manual entry control API targets wrong account' }
  foreach ($Control in @('entry-trend','manual-entry','manual-status','manual-dialog','manual-price','manual-floor','manual-terms','manual-confirm')) {
    if (!$ExtraMonitor.Contains(('id="'+$Control+'"'))) { throw "Missing manual entry control $Control" }
  }
  $ChartHeading=[regex]::Match($ExtraMonitor,'(?s)<section id="comparison-chart-panel".*?<div class="chart-toolbar">').Value
  if (!$ChartHeading.Contains('id="manual-entry"') -or $ChartHeading.Contains('id="manual-status"')) { throw 'Unexpected feedback row in the chart header' }
  if ($ExtraMonitor -match 'id="entry-(high|low|spread|threshold)"') { throw 'Removed manual entry figures still visible' }
  $MonitorScript=(Invoke-WebRequest "$Base/assets/monitor-shell.js").Content
  if (!$MonitorScript.Contains('manual_preview') -or !$MonitorScript.Contains('manual_entry')) { throw 'Manual quote preview or confirmation missing' }
  if (!$MonitorScript.Contains('q.minimum_spread')) { throw 'Manual order spread floor missing' }
  # No credentials or real orders. Never use a valid ticket during a smoke test.
  $Preview=@{command='manual_preview';id=[guid]::NewGuid().ToString()} | ConvertTo-Json -Compress
  $PreviewReply=Invoke-RestMethod "$Base$($ExtraProfile.control_api)" -Method Post -ContentType 'application/json' -Headers @{'X-Inventory-Token'=$Extra.csrf} -Body $Preview
  if ($PreviewReply.ok -ne $false -or $PreviewReply.data.ticket) { throw 'Unloaded account received a manual trade quote' }
  if ((Invoke-WebRequest "$Base/accounts").Content -notmatch 'addAccount') { throw 'Account management missing' }
  # Exercise the shipped collector with Windows PowerShell 5.1, not only pwsh.
  foreach ($Name in @('Check-Upgrade.cmd','Check-Upgrade.ps1','DiagnosticsSqlite.cs','rc64升级说明.txt')) {
    if (!(Test-Path -LiteralPath (Join-Path (Split-Path $Exe) $Name) -PathType Leaf)) { throw "Missing packaged file $Name" }
  }
  # No loaded account. Give the bundled collector a synthetic, empty history
  # while the EXE is already serving HTTP, so CLI routing is exercised too.
  $StatsId=$ExtraProfile.id
  $StatsSource=Join-Path $Root "profiles\$StatsId-live\runtime\inventory.sqlite"
  $StatsExe=(Resolve-Path -LiteralPath $Exe).Path
  @'
import json, pathlib, sqlite3, subprocess, sys
path = pathlib.Path(sys.argv[1])
path.parent.mkdir(parents=True, exist_ok=True)
missing = path.with_name("missing ledger.sqlite")
probe = subprocess.run([sys.argv[2], "entry-stats", "--source", str(missing)],
                       capture_output=True, timeout=15)
if missing.exists() or probe.returncode != 0 or json.loads(probe.stdout) != {"available": False}:
    raise RuntimeError("Missing ledger created or misreported as a valid sample")
path.touch(exist_ok=False)
state = dict(config=dict(market="openai"), fills={}, pending=None, lots=[],
             positions=[dict(units=0), dict(units=0)])
with sqlite3.connect(path) as db:
    db.execute("CREATE TABLE state(id INTEGER PRIMARY KEY, body TEXT)")
    db.execute("INSERT INTO state VALUES(1, ?)", (json.dumps(state),))
    db.execute("CREATE TABLE events(seq INTEGER PRIMARY KEY, at_ms INTEGER, kind TEXT, body TEXT)")
db.close()
'@ | python - $StatsSource $StatsExe
  if ($LASTEXITCODE) { throw 'Entry statistics fixture failed' }
  $BeforeStats=(Get-FileHash -LiteralPath $StatsSource -Algorithm SHA256).Hash
  $Collector=Join-Path (Split-Path $Exe) 'Read-Diagnostics.ps1'
  & powershell.exe -NoProfile -ExecutionPolicy Bypass -File $Collector -Port $Port -DataDirectory $Root -OutputDirectory $Root -Samples 1 -IntervalSeconds 0 -SkipNetwork
  if ($LASTEXITCODE) { throw 'Packaged diagnostics failed on Windows PowerShell' }
  $Bundle=Get-ChildItem $Root -Filter 'CPA-Diagnostics-*.zip' | Select-Object -First 1
  Expand-Archive $Bundle.FullName (Join-Path $Root 'diagnostics-check')
  $ReportText=Get-Content (Join-Path $Root 'diagnostics-check/report.json') -Raw -Encoding utf8
  $Report=$ReportText | ConvertFrom-Json
  if ($ReportText.Contains($Status.csrf) -or !$Report.read_only -or $Report.observations.Count -ne 3) { throw 'Diagnostic redaction or schema failed' }
  $Stats=$Report.ledgers.$StatsId.entry_execution_stats
  if (!$Stats.available -or (Get-FileHash -LiteralPath $StatsSource -Algorithm SHA256).Hash -ne $BeforeStats) {
    throw 'Packaged entry statistics unavailable or changed the ledger'
  }
  foreach ($Mode in 'sequential','parallel') {
    if ($Stats.$Mode.samples -ne 0) { throw "Expected no $Mode samples" }
    foreach ($Field in 'first_pair_pct','needs_completion_pct','mean_unhedged_ms','rollback_net_loss_u','rollback_loss_per_100_u') {
      if (!$Stats.$Mode.PSObject.Properties[$Field] -or $null -ne $Stats.$Mode.$Field) { throw "Empty $Mode metric $Field must be null" }
    }
  }
  Remove-Item -LiteralPath $StatsSource
  foreach ($Observation in $Report.observations) {
    Assert-OpenaiEntryPolicy $Observation.recovery_policy.openai_entry
    if (!$Observation.available -or $Observation.loaded -or $null -ne $Observation.snapshot) { throw 'Unloaded account misreported as a position' }
    if ($Observation.recovery_policy.max_slippage_bps -ne 5 -or $Observation.recovery_policy.retry_interval_ms -ne 3000 -or
        $Observation.recovery_policy.lighter_parallel_close -ne 'order_vwap_single_topup_then_reduce') { throw 'Recovery policy missing from diagnostics' }
  }
  if ($Report.health.build.source_commit -ne $Build.source_commit) { throw 'Diagnostic build identity failed' }
  $Anth = (Invoke-RestMethod "$Base/api/anth-inventory").data
  if (($Anth.recovery_policy | ConvertTo-Json -Compress) -ne ($Policy | ConvertTo-Json -Compress)) { throw 'Markets have different recovery policies' }
  if ($Anth.profile.market -ne 'anth' -or $Anth.profile.mode -ne 'live' -or $Anth.view -or $Anth.configured -or $Anth.vault_unlocked) { throw 'ANTH profile is not empty/isolated' }
  if ($Anth.csrf -eq $Status.csrf) { throw 'Profiles share a control token' }
  $CrossProfile = Invoke-RestMethod "$Base/api/anth-portable" -Method Post -ContentType 'application/json' -Headers @{'X-Inventory-Token'=$Status.csrf} -Body '{"command":"start","id":"cross-profile","confirmation":"START_ANTH_LIVE_STRATEGY"}'
  if ($CrossProfile.ok) { throw 'OPENAI token controlled ANTH' }
  $AnthPage=(Invoke-WebRequest "$Base/anth").Content
  if ($AnthPage -notmatch 'Cross-Platform Arbitrage' -or $AnthPage -notmatch 'ANTH 账号1 实盘') { throw 'ANTH product/market title is incorrect' }
  if ($AnthPage -notmatch '/api/anth-portable' -or $AnthPage -notmatch 'START_ANTH_LIVE_STRATEGY') { throw 'ANTH control routing is incorrect' }
  if ($AnthPage -notmatch 'CONFIRM_ANTH_ROLLBACK_RECOVERY' -or $AnthPage -match 'CONFIRM_OPENAI_ROLLBACK_RECOVERY') { throw 'Manual recovery targets wrong market' }
  foreach ($Pair in @(@('openai',$Status,'/api/portable'),@('anth',$Anth,'/api/anth-portable'))) {
    $Label=$Pair[0].ToUpperInvariant()
    $RecoveryHeaders=@{'X-Inventory-Token'=$Pair[1].csrf}
    $Missing=Invoke-RestMethod "$Base$($Pair[2])" -Method Post -ContentType 'application/json' -Headers $RecoveryHeaders -Body '{"command":"confirm_rollback_recovery","id":"missing-confirmation"}'
    if ($Missing.ok) { throw 'Missing recovery confirmation accepted' }
    $Request=@{command='confirm_rollback_recovery';id='empty-recovery';confirmation="CONFIRM_${Label}_ROLLBACK_RECOVERY"} | ConvertTo-Json -Compress
    $Empty=Invoke-RestMethod "$Base$($Pair[2])" -Method Post -ContentType 'application/json' -Headers $RecoveryHeaders -Body $Request
    if ($Empty.ok) { throw 'Unloaded account recovered' }
  }
  foreach ($Profile in @($Status.profile,$Anth.profile,$ExtraProfile)) {
    $Current=(Invoke-RestMethod "$Base$($Profile.inventory_api)").data
    $Headers=@{'X-Inventory-Token'=$Current.csrf}
    $Page=(Invoke-WebRequest "$Base$($Profile.control_path)").Content
    $Confirmation='RESUME_'+$Profile.id.ToUpperInvariant()+'_PROTECTED_EXITS'
    if (!$Page.Contains($Confirmation) -or !$Page.Contains('resume_protected_exits')) { throw 'Protected exits button targets wrong account' }
    foreach ($Confirm in @('',$Confirmation)) {
      $Request=@{command='resume_protected_exits';id=[guid]::NewGuid().ToString();confirmation=$Confirm} | ConvertTo-Json -Compress
      $Reply=Invoke-RestMethod "$Base$($Profile.control_api)" -Method Post -ContentType 'application/json' -Headers $Headers -Body $Request
      if ($Reply.ok) { throw 'Unloaded account resumed protected exits' }
    }
  }
  $RecoveryScript=Join-Path (Split-Path $Exe) 'Confirm-Rollback-Recovery.ps1'
  $ParseErrors=$null; $Tokens=$null
  [System.Management.Automation.Language.Parser]::ParseFile($RecoveryScript,[ref]$Tokens,[ref]$ParseErrors) | Out-Null
  if ($ParseErrors.Count) { throw 'Packaged recovery script does not parse' }
  $RecoveryProbe=Start-Process -FilePath 'powershell.exe' -ArgumentList @('-NoProfile','-ExecutionPolicy','Bypass','-File',('"{0}"' -f $RecoveryScript),'-Market','openai','-Port',"$Port") -RedirectStandardOutput (Join-Path $Root 'recovery-probe.out') -RedirectStandardError (Join-Path $Root 'recovery-probe.err') -Wait -PassThru
  if ($RecoveryProbe.ExitCode -eq 0) { throw 'PowerShell 5.1 recovery script accepted an unloaded account' }
  if ((Get-Content (Join-Path $Root 'recovery-probe.err') -Raw) -notmatch 'Load the account and original ledger first') { throw 'PowerShell 5.1 recovery script failed before its account guard' }
  if ((Invoke-WebRequest "$Base/anth-inventory").Content -notmatch 'quantityDecimals":5') { throw 'ANTH quantity scale missing' }
  $Monitor = (Invoke-WebRequest "$Base/openai-inventory").Content
  if ($Monitor -notmatch '/assets/openai-market-visuals.js') { throw 'Chart asset missing' }
  if ($Monitor -notmatch '/assets/inventory-components.js') { throw 'Inventory components missing' }
  # The caption was removed. Check the shipped interval definition and controls directly.
  if (!$Monitor.Contains('/assets/monitor-shell.js') -or !$Monitor.Contains('id="entry-trend"') -or !$Monitor.Contains('8 小时行情')) { throw 'Eight-hour glass monitor missing' }
  if (!$ChartScript.Contains("'5m':{ms:300000,slots:96,label:'5 分钟',span:'8 小时'}")) { throw 'Five-minute chart must cover eight hours' }
  if (!$Monitor.Contains('id="comparison-period-5m"') -or !$Monitor.Contains('id="comparison-chart-entry"') -or !$Monitor.Contains('id="comparison-chart-exit"')) { throw 'Five-minute candle controls missing' }
  foreach ($Source in @($Monitor,$ExtraMonitor,$ChartScript)) {
    if ($Source.Contains('comparison-chart-caption') -or $Source.Contains('盘口第一档 · U / 份')) { throw 'Removed K-line subtitle still present' }
  }
  foreach ($Asset in @('glass-ui.js','control-center.js','control-center.css','monitor-shell.js','monitor.css','brand-glass.png','glass-background.webp','phosphor/style.css','phosphor/Phosphor.woff2')) {
    $AssetResponse=Invoke-WebRequest "$Base/assets/$Asset"
    if ($AssetResponse.StatusCode -ne 200 -or $AssetResponse.RawContentLength -le 0) { throw "Packaged UI asset unavailable: $Asset" }
  }
  $ChartSource=(Invoke-WebRequest "$Base/assets/openai-market-visuals.js").Content
  foreach ($Period in @('5m','1h','4h','1d')) {
    if (!$ExtraMonitor.Contains("comparison-period-$Period")) { throw "Missing OPENAI period selector $Period" }
  }
  if (!$ExtraMonitor.Contains('research_candles') -or !$ChartSource.Contains('research_candles')) { throw 'Stored chart history is not wired to the monitor' }
  if ($ChartSource -notmatch 'data-candle' -or $ChartSource -notmatch 'function spreadAxis') { throw 'Packaged candle chart or automatic scale missing' }
  if (!$ChartSource.Contains('data-trade-marker')) { throw 'Spread candle trade markers missing' }
  if (!$ChartSource.Contains('manual_entry_ids') -or !$ChartSource.Contains('data-manual')) { throw 'Manual candle markers missing' }
  if (!$Monitor.Contains('id="comparison-direction"') -or !$Monitor.Contains('id="comparison-spread"') -or $Monitor.Contains('MA5m') -or $Monitor.Contains('真实账户 · 只读')) { throw 'Unexpected OPENAI monitor header' }
  $InventoryScript=(Invoke-WebRequest "$Base/assets/inventory-components.js").Content
  if (!$InventoryScript.Contains('window.InventoryComponents')) { throw 'Inventory component asset unavailable' }
  if (!$InventoryScript.Contains('breakeven_exit') -or !$InventoryScript.Contains('group_loss_limit')) { throw 'Per-group exit details missing' }
  if (!$InventoryScript.Contains('entry_status') -or !$InventoryScript.Contains('同价加仓') -or !$InventoryScript.Contains('阶梯加仓') -or $InventoryScript.Contains("label:'方向'")) { throw 'Paired lot entry status column is missing or stale' }
  if (!$InventoryScript.Contains('daily-profit') -or $InventoryScript.Contains('最近成交')) { throw 'Daily profit chart missing or legacy fill table still present' }
  if (!$InventoryScript.Contains('daily-opportunities') -or !$InventoryScript.Contains('view.opportunities') -or !$InventoryScript.Contains('未抓住')) { throw 'K-line opportunity counts unavailable' }
  if (!$InventoryScript.Contains('risk.estimated_total_pnl') -or !$InventoryScript.Contains('depth_complete') -or !$Monitor.Contains('quotes.every(q=>q.fresh)')) { throw 'Net profit estimate or quote freshness guard missing' }
  $ControlPage = (Invoke-WebRequest "$Base/").Content
  if ($ControlPage -notmatch '/api/portable') { throw 'Control page missing' }
  if ($ControlPage -notmatch 'Cross-Platform Arbitrage' -or $ControlPage -notmatch 'OPENAI 账号1 实盘') { throw 'OPENAI product/market title is incorrect' }
  $Rejected = Invoke-RestMethod "$Base/api/portable" -Method Post -ContentType 'application/json' -Body '{"command":"launch","id":"csrf-probe"}'
  if ($Rejected.ok) { throw 'Missing token was accepted' }
  $CrossSite = Invoke-RestMethod "$Base/api/openai-inventory" -Headers @{Origin='https://untrusted.example'}
  if ($CrossSite.ok) { throw 'Cross-origin status was accepted' }
  $Headers = @{'X-Inventory-Token'=$Status.csrf}
  $NoAccounts = Invoke-RestMethod "$Base/api/portable" -Method Post -ContentType 'application/json' -Headers $Headers -Body '{"command":"start","id":"no-account","confirmation":"START_OPENAI_LIVE_STRATEGY"}'
  if ($NoAccounts.ok) { throw 'Empty package started trading' }
  if (Test-Path (Join-Path $Root 'runtime/openai-inventory/live.sqlite')) { throw 'Ledger created without an account' }
  # Launching again must reuse the first process, not create another service.
  $Second = Start-Process -FilePath (Resolve-Path $Exe) -ArgumentList @('--no-browser','--port',"$Port",'--data-dir',('"{0}"' -f $Root)) -PassThru
  if (!$Second.WaitForExit(10000) -or $Second.ExitCode -ne 0) { throw 'Second launch did not reuse first instance' }
  $BadQuit = Invoke-RestMethod "$Base/api/portable" -Method Post -ContentType 'application/json' -Headers $Headers -Body '{"command":"quit","id":"no-confirm"}'
  if ($BadQuit.ok -or $Process.HasExited) { throw 'Quit confirmation was bypassed' }
  $Quit = Invoke-RestMethod "$Base/api/portable" -Method Post -ContentType 'application/json' -Headers $Headers -Body '{"command":"quit","id":"smoke-quit","confirmation":"QUIT_PROGRAM"}'
  if (!$Quit.ok -or !$Process.WaitForExit(10000)) { throw 'Graceful exit failed' }
  # Reopen the same data root: catalog survives, tokens do not.
  $Process=Start-Process -FilePath (Resolve-Path $Exe) -ArgumentList @('--no-browser','--port',"$Port",'--data-dir',('"{0}"' -f $Root)) -PassThru
  $Restored=$null
  for ($i=0;$i -lt 60;$i++) { Start-Sleep -Milliseconds 250; try { $Restored=(Invoke-RestMethod "$Base/api/accounts").data;break } catch {} }
  if (!$Restored -or $Restored.profiles.Count -ne 3 -or $Restored.csrf -eq $List.csrf) { throw 'Profile catalog restart failed' }
  $RestoredExtra=(Invoke-RestMethod "$Base$($ExtraProfile.inventory_api)").data
  if ($RestoredExtra.profile.capital_multiplier -ne 10 -or $RestoredExtra.profile.id -ne $ExtraProfile.id -or $RestoredExtra.csrf -eq $Extra.csrf -or $RestoredExtra.configured) { throw 'Restored account lost identity or retained session token' }
  $Quit=Invoke-RestMethod "$Base$($ExtraProfile.control_api)" -Method Post -ContentType 'application/json' -Headers @{'X-Inventory-Token'=$RestoredExtra.csrf} -Body '{"command":"quit","id":"second-quit","confirmation":"QUIT_PROGRAM"}'
  if (!$Quit.ok -or !$Process.WaitForExit(10000)) { throw 'Dynamic profile cannot exit whole backend' }
  Write-Output 'PASS: Windows EXE, power request, pages, CSRF, origin, no trading, single instance and exit.'
} finally {
  if (!$Process.HasExited) { Stop-Process -Id $Process.Id -Force }
  Remove-Item -LiteralPath $Root -Recurse -Force
}
