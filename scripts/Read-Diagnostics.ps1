# Read-only support bundle. No orders, controls, settings changes, raw ledgers or credentials are exported.
[CmdletBinding()]
param(
  [ValidateRange(1024,65535)][int]$Port=18794,
  [string]$DataDirectory=(Join-Path $PSScriptRoot 'data'),
  [string]$OutputDirectory=[Environment]::GetFolderPath('Desktop'),
  [ValidateRange(1,6)][int]$Samples=3,
  [ValidateRange(0,15)][int]$IntervalSeconds=5,
  [switch]$SkipNetwork
)
$ErrorActionPreference='Stop'
$script:Problems=New-Object 'System.Collections.Generic.List[string]'
function Ref($value) {
  if ($null -eq $value) { return $null }
  $hash=[Security.Cryptography.SHA256]::Create()
  try { return ([BitConverter]::ToString($hash.ComputeHash([Text.Encoding]::UTF8.GetBytes([string]$value)))).Replace('-','').Substring(0,20).ToLower() }
  finally { $hash.Dispose() }
}
function SafeText($value) {
  $s=[string]$value
  $s=$s -replace '(?i)https?://\S+','[url omitted]' -replace '(?i)Bearer\s+\S+','[token omitted]'
  $s=$s -replace '(?i)0x[0-9a-f]{40,}','[hex omitted]' -replace '[A-Za-z0-9_+/=-]{24,}','[long value omitted]'
  $s=$s -replace '[\w.+-]+@[\w.-]+\.[A-Za-z]{2,}','[email omitted]'
  if ($s.Length -gt 1200) { $s=$s.Substring(0,1200) }
  return $s
}
function Read-Local([string]$Path) {
  $req=[Net.HttpWebRequest]::Create("http://127.0.0.1:$Port$Path")
  $req.Proxy=$null; $req.Timeout=2500; $req.ReadWriteTimeout=2500
  $res=$req.GetResponse()
  try {
    $reader=New-Object IO.StreamReader($res.GetResponseStream(),[Text.Encoding]::UTF8)
    try { $text=$reader.ReadToEnd(); if ($text.Length -gt 16777216) { throw 'Response size limit' }; return ($text | ConvertFrom-Json) }
    finally { $reader.Dispose() }
  } finally { $res.Dispose() }
}
function Book-View($book) {
  if ($null -eq $book) { return $null }
  return [ordered]@{
    connected=$book.connected; received_ms=$book.received_ms
    bid=$(if ($null -ne $book.bids -and @($book.bids).Count -gt 0) { $book.bids[0].price })
    ask=$(if ($null -ne $book.asks -and @($book.asks).Count -gt 0) { $book.asks[0].price })
    bid_levels=@($book.bids | Where-Object { $null -ne $_ }).Count
    ask_levels=@($book.asks | Where-Object { $null -ne $_ }).Count
    bid_units=($book.bids | Measure-Object -Property units -Sum).Sum
    ask_units=($book.asks | Measure-Object -Property units -Sum).Sum
  }
}
function Pullback-Sample($sample) {
  if ($null -eq $sample -or $sample -isnot [PSCustomObject]) { return $null }
  # Keep the decision clock from the strategy, never estimate it from the
  # five-second collector interval or the age of a quote.
  # Explicit nulls avoid serializing an empty pipeline as {} in Windows PowerShell 5.1.
  $out=[ordered]@{ direction=$null; trend=$null; reason_code=$null; reason=$null }
  foreach ($key in @('at_ms','peak_at_ms','confirmation_started_ms','confirmed_ms','required_ms')) {
    $n=$sample.$key
    $out[$key]=$null
    if (($n -is [int] -or $n -is [long]) -and $n -ge 0 -and $n -lt 253402272000000) { $out[$key]=$n }
  }
  foreach ($key in @('high_8h','peak','last_filled_peak','next_peak_min','spread','protected_spread','pullback','required_pullback')) {
    $v=$sample.$key
    $out[$key]=$null
    if ($v -is [string] -and $v -cmatch '\A-?[0-9]{1,29}(?:\.[0-9]{1,28})?\z') { $out[$key]=$v }
  }
  if ($sample.direction -is [string] -and $sample.direction -cin @('lighter_short','lighter_long')) { $out.direction=$sample.direction }
  if ($sample.trend -is [string] -and $sample.trend -cin @('rising','falling','sideways')) { $out.trend=$sample.trend }
  if ($sample.reason_code -is [string] -and $sample.reason_code -cmatch '\A[a-z][a-z0-9_]{0,63}\z') { $out.reason_code=$sample.reason_code }
  if ($sample.reason -is [string] -and $sample.reason -match '[一-龥]') { $out.reason=(SafeText $sample.reason) -replace '[\r\n]+',' ' }
  return $out
}
function Pullback-View($details) {
  if ($null -eq $details -or $details -isnot [PSCustomObject]) { return $null }
  return [ordered]@{
    current=(Pullback-Sample $details.current)
    last_interruption=(Pullback-Sample $details.last_interruption)
    last_confirmed=(Pullback-Sample $details.last_confirmed)
  }
}
function Format-Amount($value) {
  $amount=[decimal]0
  $culture=[Globalization.CultureInfo]::InvariantCulture
  if ($null -eq $value -or ![decimal]::TryParse($value,[Globalization.NumberStyles]::Number,$culture,[ref]$amount)) { return '—' }
  $format=if ($amount -ne 0 -and [Math]::Abs($amount) -lt 0.01) { '0.00##########################' } else { '0.00' }
  return $amount.ToString($format,$culture)+' U'
}
function Pullback-Text($sample) {
  $at=if ($null -ne $sample.at_ms) { [DateTimeOffset]::FromUnixTimeMilliseconds($sample.at_ms).ToOffset([TimeSpan]::FromHours(8)).ToString('MM-dd HH:mm:ss') } else { '时间未知' }
  $peak=Format-Amount $sample.peak
  $drop=Format-Amount $sample.pullback
  $progress=if ($null -ne $sample.confirmed_ms -and $null -ne $sample.required_ms) {
    [string]::Format([Globalization.CultureInfo]::InvariantCulture,'{0:0.###}/{1:0.###} 秒',($sample.confirmed_ms/1000.0),($sample.required_ms/1000.0))
  } else { '—' }
  $reason=if ($sample.reason) { $sample.reason } elseif ($sample.reason_code) { $sample.reason_code } else { '原因未知' }
  return '{0}  峰值 {1}，回落 {2}，确认 {3}，{4}' -f $at,$peak,$drop,$progress,$reason
}
function Request-View($r) {
  if ($null -eq $r) { return $null }
  return [ordered]@{
    order_ref=(Ref $r.id); venue=$r.venue; side=$r.side; units=$r.units; limit=$r.limit
    reduce_only=$r.reduce_only; created_ms=$r.created_ms; expires_ms=$r.expires_ms; signed_expires_ms=$r.signed_expires_ms
  }
}
function Timing-Fields($source,[string[]]$names) {
  if ($source -isnot [PSCustomObject]) { return $null }
  $out=[ordered]@{}
  foreach ($name in $names) {
    $n=$source.$name
    $out[$name]=$null
    if (($n -is [int] -or $n -is [long]) -and $n -ge 0 -and $n -lt 253402272000000) { $out[$name]=$n }
  }
  return $out
}
function Entry-TimingView($timing) {
  $out=Timing-Fields $timing @('started_ms','reserved_ms','originals_confirmed_ms','accounts_verified_ms','completion_window_ms','completion_submit_ms','rollback_submit_ms','total_ms')
  if ($null -eq $out) { return $null }
  foreach ($venue in 'lighter','entropy') {
    $out[$venue]=Timing-Fields $timing.$venue @('submit_ms','lookup_ms','lookup_count','preflight_ms','send_ms','orders_ms','fills_ms','accounts_ms')
  }
  return $out
}
function Parallel-EntryView($entry) {
  if ($entry -isnot [PSCustomObject]) { return $null }
  $out=[ordered]@{
    completion=(Request-View $entry.completion)
    reason=(SafeText $entry.reason)
    timing=(Entry-TimingView $entry.timing)
  }
  foreach ($key in @('started_ms','observed_ms','completion_cutoff_ms')) {
    $n=$entry.$key
    $out[$key]=$null
    if (($n -is [int] -or $n -is [long]) -and $n -ge 0 -and $n -lt 253402272000000) { $out[$key]=$n }
  }
  foreach ($key in @('completion_terminal','rollback')) {
    $out[$key]=$null
    if ($entry.$key -is [bool]) { $out[$key]=$entry.$key }
  }
  return $out
}
function Pending-View($p) {
  if ($null -eq $p) { return $null }
  $r=[ordered]@{}
  $m=$p.minimum_recovery
  foreach ($phase in @('first','hedge','repair','align_close','unwind_hedge')) { $r[$phase]=Request-View $p.$phase }
  return [ordered]@{
    operation_ref=(Ref $p.id); action=$p.action; level=$p.level; min_entry_spread=$p.min_entry_spread; created_ms=$p.created_ms; requested_units=$p.requested_units
    first_venue=$p.first_venue; first_filled=$p.first_filled; hedge_filled=$p.hedge_filled; repair_filled=$p.repair_filled
    first_terminal=$p.first_terminal; hedge_terminal=$p.hedge_terminal; repair_terminal=$p.repair_terminal
    align_close_terminal=$p.align_close_terminal; unwind_hedge_terminal=$p.unwind_hedge_terminal
    align_close_filled=$p.align_close_filled; unwind_hedge_filled=$p.unwind_hedge_filled
    close_lot_ref=(Ref $p.close_lot_id); close_allocations=@($p.close_allocations | Where-Object { $null -ne $_ } | ForEach-Object { [ordered]@{lot_ref=(Ref $_.lot_id); units=$_.units} })
    failed=$p.failed; repair_attempt=$p.repair_attempt; repair_retry_after_ms=$p.repair_retry_after_ms
    entry_slippage_bps=$p.entry_slippage_bps; profit_slippage_bps=$p.profit_slippage_bps
    recovery_slippage_bps=$p.recovery_slippage_bps; recovery_wait_reason=(SafeText $p.recovery_wait_reason)
    minimum_recovery=$(if ($null -ne $m) { [ordered]@{
      venue=$(if ($m.lighter -is [bool] -and $m.lighter) { 'lighter' } elseif ($null -eq $m.lighter -or $m.lighter -is [bool]) { 'entropy' })
      original_units=$m.original_units; added_units=$m.added_units; exited_units=$m.exited_units
      add_attempts=$m.add_attempts; exit_attempts=$m.exit_attempts; add_blocked=$m.add_blocked; current=(Request-View $m.current)
      retry_after_ms=$m.retry_after_ms; last_fill_ms=$m.last_fill_ms; reason=(SafeText $m.reason)
    } })
    entry_hedge_retry=$(if ($null -ne $p.entry_hedge_retry) { [ordered]@{attempt=$p.entry_hedge_retry.attempt; after_ms=$p.entry_hedge_retry.after_ms; abandoned=$p.entry_hedge_retry.abandoned; reason=(SafeText $p.entry_hedge_retry.reason)} })
    parallel_entry=(Parallel-EntryView $p.parallel_entry)
    quote_wait_started_ms=$p.quote_wait_started_ms; requests=$r
  }
}
function Emergency-View($e) {
  if ($null -eq $e) { return $null }
  return [ordered]@{
    operation_ref=(Ref $e.id); requested_ms=$e.requested_ms; completed_ms=$e.completed_ms; flat_confirmed_ms=$e.flat_confirmed_ms
    remaining_units=$e.remaining_units; observed_ms=$e.observed_ms; next_attempt_ms=$e.next_attempt_ms
    account_retry=@($e.account_retry | Select-Object attempts,after_ms)
    warnings=@($e.warnings | ForEach-Object { SafeText $_ }); accounting_error=(SafeText $e.accounting_error)
    prior=@($e.prior | ForEach-Object { [ordered]@{terminal=$_.terminal; request=(Request-View $_.request); lookup_retry=($_.lookup_retry | Select-Object attempts,after_ms); lookup_note=(SafeText $_.lookup_note)} })
    orders=@($e.orders | Select-Object -Last 40 | ForEach-Object { [ordered]@{terminal=$_.terminal; request=(Request-View $_.request); lookup_retry=($_.lookup_retry | Select-Object attempts,after_ms); lookup_note=(SafeText $_.lookup_note)} })
    order_count=$e.next_sequence; buffered_fill_count=@($e.fills.PSObject.Properties).Count
    buffered_fills=@($e.fills.PSObject.Properties.Value | Sort-Object time_ms -Descending | Select-Object -First 120 | ForEach-Object { [ordered]@{fill_ref=(Ref $_.id); order_ref=(Ref $_.order_id); venue=$_.venue; side=$_.side; units=$_.units; price=$_.price; fee=$_.fee; time_ms=$_.time_ms} })
  }
}
function Snapshot-View($s) {
  if ($null -eq $s) { return $null }
  $fills=@($s.fills.PSObject.Properties.Value)
  $from=if ($null -ne $s.pending) { [long]$s.pending.created_ms-300000 } else { [long]0 }
  $to=if ($null -ne $s.pending) { [long]$s.pending.created_ms+600000 } else { [long]::MaxValue }
  # A late recovery can fill hours after the original close. Retain just
  # this operation's additional fills outside the normal diagnostic window.
  $minimumPrefix=if ($null -ne $s.pending.minimum_recovery -and $s.pending.id) { [string]$s.pending.id+'-v2-min-' }
  $selected=@($fills | Where-Object {
    $null -ne $_ -and (($_.time_ms -ge $from -and $_.time_ms -le $to) -or
      ($minimumPrefix -and ([string]$_.order_id).StartsWith($minimumPrefix,[StringComparison]::Ordinal)))
  } | Sort-Object time_ms -Descending | Select-Object -First 120)
  return [ordered]@{
    status=$s.status; reason=(SafeText $s.reason); reason_ref=(Ref $s.reason)
    emergency_exit=(Emergency-View $s.emergency_exit)
    deferred_rules_recovery=$s.deferred_rules_recovery; paused=$s.paused; stop_requested=$s.stop_requested; resume_after_recovery=$s.resume_after_recovery; close_requested=$s.close_requested; stop_after_close=$s.stop_after_close
    entry_margin_block=$(if ($null -ne $s.entry_margin_block) { [ordered]@{venue=$s.entry_margin_block.venue; at_ms=$s.entry_margin_block.at_ms; order_ref=(Ref $s.entry_margin_block.order_id); rejection=(SafeText $s.entry_margin_block.rejection)} }); consecutive_rollbacks=$s.consecutive_rollbacks; recovery_after_ms=$s.recovery_after_ms
    automatic_entry_pause=$(if ($null -ne $s.automatic_entry_pause) { [ordered]@{cause=(SafeText $s.automatic_entry_pause.cause); since_ms=$s.automatic_entry_pause.since_ms; active=$s.automatic_entry_pause.active; reason=(SafeText $s.automatic_entry_pause.reason)} })
    entry_funding_wait=$(if ($null -ne $s.entry_funding_wait) { [ordered]@{retry_after_ms=$s.entry_funding_wait.retry_after_ms; reason=(SafeText $s.entry_funding_wait.reason)} })
    orphan=($null -ne $s.live_orphan); loss_stop=($null -ne $s.loss_stop)
    held_groups=@($s.lots).Count; closed_groups=$s.closed_groups
    lot_units_sum=($s.lots | Measure-Object units -Sum).Sum
    ledger=@(for ($i=0; $i -lt @($s.positions).Count; $i++) { [ordered]@{venue=@('lighter','entropy')[$i]; units=$s.positions[$i].units} })
    lots=@($s.lots | Select-Object @{Name='lot_ref';Expression={Ref $_.id}},level,units,opened_ms,entry_spread,@{Name='trailing_low';Expression={
      if ($null -ne $s.trailing_lows -and $_.id) { $s.trailing_lows.PSObject.Properties[$_.id].Value }
    }},@{Name='group_stop_triggered';Expression={
      if ($null -ne $s.group_stops -and $_.id) {
        $triggered=$s.group_stops.PSObject.Properties[$_.id].Value
        if ($triggered -is [bool]) { $triggered }
      }
    }})
    sequence=$s.sequence; last_sample_ms=$s.last_sample_ms; last_action_ms=$s.last_action_ms; armed=$s.armed; first_armed=$s.first_armed
    direction=$s.direction; anchor=$s.anchor; entry_high_water=$s.entry_high_water; time_adds_used=$s.time_adds_used; last_open_completed=$s.last_open_completed
    time_add_rebased_ms=$s.time_add_rebased_ms
    pending=(Pending-View $s.pending)
    rules=($s.config | Select-Object market,mode,moving_spread,grid,grid_spacing,max_groups,capital_multiplier,group_notional,leverage,entry_offset,entry_threshold_cap,entry_confirmation_ms,decision_ms,mean_window_ms,book_max_age_ms,account_max_age_ms,operation_timeout_ms,execution_slippage_bps,entry_slippage_bps,max_notional_per_venue,min_free_margin,max_loss_usdc,fee_lighter,fee_entropy,exit_profit_reserve,close_slice_notional,group_take_profit,exit_policy,auto_neutralize,@{Name='accumulation';Expression={$_.accumulation | Select-Object interval_ms,max_time_adds,quota_scope,entry_floor,contraction_ratio}})
    funding_synced_ms=$s.funding_synced_ms
    fills_in_operation_window=@($selected | ForEach-Object { [ordered]@{fill_ref=(Ref $_.id); order_ref=(Ref $_.order_id); venue=$_.venue; side=$_.side; units=$_.units; price=$_.price; fee=$_.fee; time_ms=$_.time_ms} })
    fills_capped=($selected.Count -eq 120)
  }
}
function Transport-View($items) {
  return @($items | Where-Object { $null -ne $_ } | ForEach-Object {
    [ordered]@{
      source=(SafeText $_.source); ws_connected=$_.ws_connected; reconnect_count=$_.reconnect_count
      ws_books=$_.ws_books; rest_books=$_.rest_books; rest_failures=$_.rest_failures
      last_ws_book_ms=$_.last_ws_book_ms; last_rest_book_ms=$_.last_rest_book_ms
      last_ws_message_ms=$_.last_ws_message_ms; last_ws_source_ms=$_.last_ws_source_ms; last_ws_source_age_ms=$_.last_ws_source_age_ms
      last_rest_response_ms=$_.last_rest_response_ms; last_rest_source_ms=$_.last_rest_source_ms; last_rest_source_age_ms=$_.last_rest_source_age_ms
      delayed_ws_books=$_.delayed_ws_books; delayed_rest_books=$_.delayed_rest_books
      rest_unusable_streak=$_.rest_unusable_streak; rest_retry_after_ms=$_.rest_retry_after_ms
      last_error_ms=$_.last_error_ms; last_error=(SafeText $_.last_error)
      history=@($_.history | Select-Object -Last 32 | ForEach-Object { [ordered]@{at_ms=$_.at_ms; kind=(SafeText $_.kind); detail=(SafeText $_.detail)} })
    }
  })
}
function Manual-View($m) {
  if ($null -eq $m -or $m.accepted -isnot [bool] -or $m.at_ms -isnot [long] -or
      $m.stage -isnot [string] -or $m.stage -cnotin @('preview','submit') -or
      $m.reason -isnot [string] -or $m.reason -cnotin @('ok','profile','account','ticket','expired','confirmation','busy','protection','full','funding','positions','stale_quote','depth','spread_floor','risk','quantity','slippage','reprice','other')) { return $null }
  return [ordered]@{at_ms=$m.at_ms; stage=$m.stage; accepted=$m.accepted; reason=$m.reason}
}
function Capture-Market($Profile) {
  $Market=[string]$Profile.market; $ProfileId=[string]$Profile.id
  $Api=if ($ProfileId -in @('openai','anth')) { "/api/$ProfileId-inventory" } else { "/api/accounts/$ProfileId/inventory" }
  $at=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
  try {
    $response=Read-Local $Api
    if (!$response.ok) { throw 'Local endpoint rejected' }
    $at=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
    $d=$response.data; $v=$d.view; $s=$v.snapshot
    if ($null -ne $d.profile.id -and $d.profile.id -ne $ProfileId) { throw 'Account profile identity mismatch' }
    if ($ProfileId -notin @('openai','anth') -and $d.profile.id -ne $ProfileId) { throw 'Missing account profile identity' }
    if ($null -ne $s) {
      $ActualMarket=if ($s.config.market) { [string]$s.config.market } else { 'openai' }
      if ($ActualMarket -ne $Market) { throw 'Account market mismatch' }
    }
    $flags=New-Object 'System.Collections.Generic.List[string]'
    if ($null -eq $s) { $flags.Add('ACCOUNT_NOT_LOADED') }
    else {
      if ($null -ne $s.pending) { $flags.Add('PENDING_OPERATION') }
      if ($s.automatic_entry_pause.active -eq $true) { $flags.Add('AUTOMATIC_ENTRY_PAUSE') }
      if ($null -ne $s.entry_margin_block) { $flags.Add('ENTRY_MARGIN_PROTECTION') }
      if ($null -ne $s.entry_funding_wait -and $s.entry_funding_wait.retry_after_ms -gt $at) { $flags.Add('ENTRY_FUNDING_WAIT') }
      if ($s.status -eq 'needs_attention') { $flags.Add('NEEDS_ATTENTION') }
      if ($null -ne $s.live_orphan) { $flags.Add('ORPHAN_INCIDENT') }
      if ($null -ne $s.loss_stop) { $flags.Add('LOSS_PROTECTION') }
      if ($null -ne $v.risk_valuation -and !$v.risk_valuation.depth_complete) { $flags.Add('RISK_VALUATION_THIN_DEPTH') }
      foreach ($venue in @('lighter','entropy')) {
        $a=@($v.accounts | Where-Object { $_.venue -eq $venue })
        $index=if ($venue -eq 'lighter') { 0 } else { 1 }
        if ($a.Count -ne 1) { $flags.Add("ACCOUNT_MISSING:$venue"); continue }
        if (!$a[0].authenticated) { $flags.Add("ACCOUNT_UNAUTHENTICATED:$venue") }
        if ($a[0].position_units -ne $s.positions[$index].units) { $flags.Add("LEDGER_MISMATCH:$venue") }
        if ($a[0].open_orders -gt 0) { $flags.Add("OPEN_ORDERS:$venue") }
        if ($a[0].observed_ms -gt $at -or $at-[long]$a[0].observed_ms -gt $s.config.account_max_age_ms) { $flags.Add("ACCOUNT_TIME_OR_AGE:$venue") }
      }
    }
    return [ordered]@{
      profile_id=$ProfileId; profile_label=(SafeText $Profile.label); market=$Market; captured_ms=$at; available=$true; loaded=($null -ne $s); flags=$flags.ToArray()
      startup_failure=$(if ($null -ne $d.startup_failure) { [ordered]@{at_ms=$d.startup_failure.at_ms; operation=(SafeText $d.startup_failure.operation); issue=[ordered]@{stage=(SafeText $d.startup_failure.issue.stage); code=(SafeText $d.startup_failure.issue.code); message=(SafeText $d.startup_failure.issue.message)}} })
      snapshot=(Snapshot-View $s)
      manual_diagnostic=(Manual-View $d.manual_diagnostic)
      pullback_diagnostics=(Pullback-View $v.pullback_diagnostics)
      recovery_policy=($d.recovery_policy | Select-Object retry_interval_ms,initial_slippage_bps,step_slippage_bps,max_slippage_bps,entry_guard_bps,profit_guard_bps,minimum_order_failure,unknown_order_action,lighter_parallel_close,@{Name='entry_hedge_retry';Expression={$_.entry_hedge_retry | Select-Object retry_interval_ms,initial_slippage_bps,slippage_bps,after_exhaustion,unknown_order_action}},@{Name='openai_entry';Expression={$_.openai_entry | Select-Object dispatch,completion_attempts,original_window_ms,completion_window_ms,total_window_ms,completion_slippage_bps,spread_concession,spread_floor}})
      accounts=@($v.accounts | Select-Object venue,position_units,open_orders,authenticated,observed_ms,equity,free_margin,isolated,leverage,@{Name='entry_margin';Expression={$_.entry_margin | Select-Object reported_available,collateral,allocated_margin,unrealized_pnl,position_value,initial_margin_fraction,mark_price,isolated_only}})
      books=@($v.books | Where-Object { $null -ne $_ } | ForEach-Object { Book-View $_ })
      risk_valuation=($v.risk_valuation | Select-Object estimated_total_pnl,depth_complete,unseen_exit_units)
      market_transport=(Transport-View $v.market_transport)
      sampling=($v.sampling | Select-Object ready,continuity_active,covered_ms,required_ms); directional_means=$v.directional_means; submission_enabled=$v.submission_enabled
      warning=(SafeText $v.transient_warning); lookup_note=(SafeText $v.order_lookup_note)
      funding_complete=$v.profit_accounting.funding_complete
      profit_accounting=($v.profit_accounting | Select-Object closed_net_profit,settled_funding,unallocated_funding,funding_complete,@{Name='lots';Expression={@($_.lots | Select-Object lot_id,remaining_funding,estimated_exit_net,take_profit_contraction,exit_spread_ceiling,trailing_rebound_spread,breakeven_exit,group_loss_limit)}})
      notifications=[ordered]@{saved=$d.notifications.saved; unlocked=$d.notifications.unlocked; delivery=($d.notifications.delivery | Select-Object enabled,pending,dropped,last_sent_ms,@{Name='error';Expression={SafeText $_.error}})}
    }
  } catch {
    $script:Problems.Add("API unavailable: $ProfileId ($($_.Exception.GetType().Name))")
    return [ordered]@{profile_id=$ProfileId; profile_label=(SafeText $Profile.label); market=$Market; captured_ms=$at; available=$false; loaded=$null; pullback_diagnostics=$null}
  }
}
function Read-Events([string]$Path,[long]$From=-1,[long]$To=-1,[switch]$ParallelEntry) {
  if ($ParallelEntry) {
    $rows=@([CpaDiagnosticsSqlite]::ParallelEntries($Path))
  } else {
    $rows=@([CpaDiagnosticsSqlite]::Events($Path,$From,$To))
  }
  $limit=120
  $events=@(foreach ($row in $rows) {
    $part=$row -split "`t",3
    $e=$part[2] | ConvertFrom-Json
    $recovery=$null
    if ($e.command -eq '"confirm_rollback_recovery"' -and $null -ne $e.evidence) {
      $recovery=[ordered]@{previous_rollbacks=$e.evidence.previous_rollbacks; margin_protection_cleared=$e.evidence.margin_protection_cleared; accounts=@($e.evidence.accounts | Select-Object venue,position_units,open_orders,authenticated,observed_ms)}
    }
    # Terminal events no longer carry pending. Keep the numeric operation sequence for correlation.
    $sequence=$null
    if (($e.sequence -is [int] -or $e.sequence -is [long]) -and $e.sequence -ge 0) { $sequence=$e.sequence }
    $kind=if ($part[1] -cmatch '\Aparallel_entry_(started|observed|deferred|reconciled|completion|minimum|rollback)\z') { $part[1] } else { SafeText $part[1] }
    $event=[ordered]@{at_ms=[long]$part[0]; kind=$kind; sequence=$sequence; status=$e.status; reason=(SafeText $e.reason); reason_ref=(Ref $e.reason); pending=(Pending-View $e.pending); groups=$e.groups; manual_recovery=$recovery}
    if ($kind -ceq 'parallel_entry_reconciled') { $event.entry_timing=Entry-TimingView $e.entry_timing }
    $event
  })
  return [ordered]@{limit=$limit; capped=($rows.Count -eq $limit); events=$events}
}
function Recent-EntryTimings($events) {
  # Rows are in reverse journal order. An observed event may be a retry or
  # a rollback. Never use the last observed time as the first reply.
  $groups=[ordered]@{}
  foreach ($event in $events) {
    if ($null -eq $event.sequence) { continue }
    $key=[string]$event.sequence
    if (!$groups.Contains($key)) {
      if ($groups.Count -ge 10) { continue }
      $groups[$key]=[ordered]@{
        sequence=$event.sequence; started_ms=$null; reconciled_ms=$null; total_ms=$null
        start_seen=$false; first_response_ms=$null; timing=$null
        completion_recorded=$null; rollback=$null; no_completion_reason=$null
      }
    }
    $row=$groups[$key]
    $pair=$event.pending.parallel_entry
    if ($event.kind -ceq 'parallel_entry_reconciled') {
      $row.reconciled_ms=$event.at_ms
      $row.timing=$event.entry_timing
    }
    if ($event.kind -ceq 'parallel_entry_started') { $row.start_seen=$true }
    if ($null -eq $pair) { continue }
    if ($null -eq $row.timing -and $null -ne $pair.timing) { $row.timing=$pair.timing }
    if ($null -eq $row.started_ms) { $row.started_ms=$pair.started_ms }
    if ($null -eq $row.completion_recorded) {
      $row.completion_recorded=($null -ne $pair.completion)
      $row.rollback=$pair.rollback
      if ($pair.rollback -and !$row.completion_recorded -and $pair.reason) {
        $row.no_completion_reason=$pair.reason -replace '[\r\n]+',' '
      }
    }
    if ($event.kind -ceq 'parallel_entry_observed' -and !$pair.rollback -and $null -eq $pair.completion -and
        $null -ne $pair.started_ms -and $event.at_ms -ge $pair.started_ms) {
      $row.first_response_ms=$event.at_ms-$pair.started_ms
    }
  }
  foreach ($row in $groups.Values) {
    if (!$row.start_seen) { $row.first_response_ms=$null }
    if ($null -ne $row.timing.started_ms) { $row.started_ms=$row.timing.started_ms }
    if ($null -ne $row.timing.total_ms) { $row.total_ms=$row.timing.total_ms }
    elseif ($null -ne $row.started_ms -and $null -ne $row.reconciled_ms -and $row.reconciled_ms -ge $row.started_ms) {
      $row.total_ms=$row.reconciled_ms-$row.started_ms
    }
    $row
  }
}
function Timing-Number($value) {
  if ($null -eq $value) { return '—' }
  return [string]$value
}
function EntryTimings-Text($rows) {
  if (!$rows.Count) { return }
  '最近同时发单耗时（含加仓，北京时间，单位毫秒）'
  '原单确认、首次持仓核对和最终核对均从原单启动计时。并行耗时不可相加，缺失项显示 —。'
  foreach ($row in $rows) {
    $t=$row.timing
    $at=if ($null -ne $row.started_ms) { [DateTimeOffset]::FromUnixTimeMilliseconds($row.started_ms).ToOffset([TimeSpan]::FromHours(8)).ToString('MM-dd HH:mm:ss') } else { '时间未知' }
    "#$($row.sequence)  $at  预留至启动 $(Timing-Number $t.reserved_ms)，首轮返回 $(Timing-Number $row.first_response_ms)，原单确认 $(Timing-Number $t.originals_confirmed_ms)，首次持仓核对 $(Timing-Number $t.accounts_verified_ms)，最终核对 $(Timing-Number $row.total_ms)"
    foreach ($venue in 'Lighter','Entropy') {
      $v=$t.$venue
      if ($null -eq $v) { continue }
      "  $venue  原单提交含首查 $(Timing-Number $v.submit_ms)，后续查单 $(Timing-Number $v.lookup_count) 次共 $(Timing-Number $v.lookup_ms)，预检 $(Timing-Number $v.preflight_ms)，发单 $(Timing-Number $v.send_ms)，查订单 $(Timing-Number $v.orders_ms)，查成交 $(Timing-Number $v.fills_ms)，查持仓 $(Timing-Number $v.accounts_ms)"
    }
    "  可用补差窗口 $(Timing-Number $t.completion_window_ms)，补差提交 $(Timing-Number $t.completion_submit_ms)，回滚提交 $(Timing-Number $t.rollback_submit_ms)"
    if ($row.no_completion_reason) { "  未补差原因 $($row.no_completion_reason)" }
    if (!$row.start_seen) { '  未取得起始事件，无法确定首轮返回耗时。' }
  }
}
function Read-EntryStats([string]$Path) {
  # The packaged CLI reads one consistent SQLite snapshot. It exits before host startup.
  if ($Path.Contains('"')) { throw 'Invalid ledger path' }
  $pi=New-Object Diagnostics.ProcessStartInfo
  $pi.FileName=Join-Path $PSScriptRoot 'Cross-Platform-Arbitrage.exe'
  $pi.WorkingDirectory=$PSScriptRoot
  $pi.Arguments='entry-stats --source "{0}"' -f $Path
  $pi.UseShellExecute=$false; $pi.CreateNoWindow=$true
  $pi.RedirectStandardOutput=$true; $pi.RedirectStandardError=$true
  $child=[Diagnostics.Process]::Start($pi)
  try {
    $stdout=$child.StandardOutput.ReadToEndAsync()
    $stderr=$child.StandardError.ReadToEndAsync()
    if (!$child.WaitForExit(20000)) { $child.Kill(); throw 'Entry stats timed out' }
    if ($child.ExitCode -ne 0 -or $stdout.Result.Length -gt 4096) { throw 'Entry stats unavailable' }
    $raw=$stdout.Result | ConvertFrom-Json
  } finally { $child.Dispose() }
  # Project only numeric aggregate fields. Never include raw stdout, stderr or exception details.
  if ($raw.available -isnot [bool] -or !$raw.available -or
      ($raw.unclassified -isnot [int] -and $raw.unclassified -isnot [long]) -or $raw.unclassified -lt 0) {
    throw 'No valid entry statistics'
  }
  $result=[ordered]@{available=$true; unclassified=$raw.unclassified}
  foreach ($mode in 'sequential','parallel') {
    $bucket=[ordered]@{}
    foreach ($key in 'started','samples','unfilled','pending','incomplete','first_pair_count','partial_pair_count','needs_completion_count','completion_filled_count','rollback_count') {
      $n=$raw.$mode.$key
      if (($n -isnot [int] -and $n -isnot [long]) -or $n -lt 0) { throw 'Invalid entry count' }
      $bucket[$key]=$n
    }
    foreach ($key in 'first_pair_pct','needs_completion_pct','mean_unhedged_ms','rollback_net_loss_u','rollback_loss_per_100_u') {
      $v=$raw.$mode.$key
      if ($null -eq $v -and $bucket.samples -eq 0) { $bucket[$key]=$null; continue }
      if ($v -isnot [string] -or $v -cnotmatch '\A-?[0-9]{1,20}(?:\.[0-9]{1,8})?\z') { throw 'Invalid entry metric' }
      $bucket[$key]=$v
    }
    $result[$mode]=$bucket
  }
  return $result
}
function EntryStats-Text($stats) {
  if (!$stats.available) { return '统计不可用，请查看采集问题。' }
  $labels=[ordered]@{sequential='先后发单'; parallel='同时发单'}
  foreach ($mode in $labels.Keys) {
    $b=$stats[$mode]
    "$($labels[$mode])  发起 $($b.started) 次，有效 $($b.samples) 次，未成交 $($b.unfilled) 次，未完成 $($b.pending) 次，记录不全 $($b.incomplete) 次"
    if (!$b.samples) { '  暂无有效样本。'; continue }
    "  首轮配对成功率 $($b.first_pair_pct)%（$($b.first_pair_count) 次，含部分等量配成 $($b.partial_pair_count) 次）"
    "  需补单比例 $($b.needs_completion_pct)%（$($b.needs_completion_count) 次），实际补腿有成交 $($b.completion_filled_count) 次"
    "  平均单边持仓 $($b.mean_unhedged_ms) 毫秒，回滚 $($b.rollback_count) 次，每 100 次有效开仓的回滚净损失 $(Format-Amount $b.rollback_loss_per_100_u)"
  }
  "无法归类 $($stats.unclassified) 次。仅统计有成交、已结束且记录完整的开仓和加仓，每次只计一笔。"
  '首轮两边成交量不等即需补单，包含直接回滚。单边时长按实际成交时间累计两边数量不等的时段。'
  '回滚净损失含对应手续费，不含资金费，负数表示净赚。'
}
function Market-Evidence($e) {
  if ($null -eq $e) { return $null }
  return [ordered]@{
    at_ms=$e.at_ms; window_ms=$e.window_ms; observed_ms=$e.observed_ms; unavailable_ms=$e.unavailable_ms
    current_bad=$e.current_bad; eligible=$e.eligible; received_ms=$e.received_ms
    reasons=@($e.reasons | ForEach-Object { SafeText $_ })
  }
}
function Read-MarketAlerts([string]$Path) {
  $raw=@([CpaDiagnosticsSqlite]::MarketState($Path))
  $state=if ($raw.Count) { $raw[0] | ConvertFrom-Json } else { $null }
  $rows=@([CpaDiagnosticsSqlite]::MarketHistory($Path))
  return [ordered]@{
    schema=$state.schema; last_sent_ms=$state.last_sent_ms; queued=($null -ne $state.outbox_id)
    evidence=(Market-Evidence $state.evidence)
    history=@($rows | ForEach-Object { $item=$_ | ConvertFrom-Json; [ordered]@{kind=(SafeText $item.kind); at_ms=$item.at_ms; evidence=(Market-Evidence $item.evidence)} })
    history_limit=64; history_capped=($rows.Count -eq 64)
  }
}
function Public-Clock([string]$Url) {
  $watch=[Diagnostics.Stopwatch]::StartNew(); $before=[DateTimeOffset]::UtcNow
  $req=[Net.HttpWebRequest]::Create($Url); $req.Method='HEAD'; $req.Timeout=3000; $req.AllowAutoRedirect=$false
  $res=$null
  try {
    try { $res=$req.GetResponse() } catch [Net.WebException] { $res=$_.Exception.Response; if ($null -eq $res) { throw } }
    $watch.Stop(); $date=[DateTimeOffset]::Parse($res.Headers['Date'])
    return [ordered]@{host=([uri]$Url).Host; http_status=[int]$res.StatusCode; rtt_ms=$watch.ElapsedMilliseconds; server_utc=$date.ToString('o'); apparent_clock_ahead_ms=[long](($before.AddMilliseconds($watch.ElapsedMilliseconds/2)-$date).TotalMilliseconds); note='HTTP Date reference only; CDN caching and system proxy may differ from venue worker connections'}
  } catch { return [ordered]@{host=([uri]$Url).Host; available=$false; error=$_.Exception.GetType().Name} }
  finally { if ($null -ne $res) { $res.Dispose() } }
}

function Checked-Profiles($Items,[switch]$FromApi) {
  $seen=@{}; $result=@()
  foreach ($p in $Items) {
    $id=[string]$p.id; $market=[string]$p.market
    if ($id -notmatch '^(openai|anth|p-[0-9a-f]{32})$' -or $market -notin @('openai','anth') -or $seen.ContainsKey($id)) { throw 'Invalid public account catalog' }
    if ($id -in @('openai','anth') -and $id -ne $market) { throw 'Legacy account market changed' }
    $scale=if ($null -eq $p.capital_multiplier) { 1 } else { [int]$p.capital_multiplier }
    if ($scale -notin @(1,10)) { throw 'Unknown account capital tier' }
    $seen[$id]=$true; $result+=[ordered]@{id=$id; market=$market; label=(SafeText $p.label); capital_multiplier=$scale}
  }
  # The host can expose only the retained OPENAI account. The on-disk
  # catalog still contains both retired identities and must remain complete.
  $single=$FromApi -and $result.Count -eq 1 -and $result[0].id -cmatch '^p-[0-9a-f]{32}\z' -and
      $result[0].market -ceq 'openai' -and $result[0].capital_multiplier -eq 10
  if (!$single -and ($result.Count -gt 32 -or !$seen.ContainsKey('openai') -or !$seen.ContainsKey('anth'))) { throw 'Incomplete public account catalog' }
  return $result
}
$profiles=@([ordered]@{id='openai';market='openai';label='OPENAI 账号1'},[ordered]@{id='anth';market='anth';label='ANTH 账号1'})
$catalogFromApi=$false
$captured=New-Object 'System.Collections.Generic.List[object]'
$health=$null; $root=$DataDirectory
try {
  $h=Read-Local '/health'
  if ($h.application -ne 'openai-paired-trader') { throw 'Unexpected application' }
  $health=[ordered]@{version=$h.version; build=($h.build | Select-Object source_commit,strategy_core_sha256,version,runtime,target,dirty); data_dir=$h.data_dir; sleep_prevention=$h.sleep_prevention; entropy_info=($h.entropy_info | Select-Object available,limit,routine_limit,used_weight,routine_weight,local_deferrals,market_recovery_limit,market_recovery_weight,market_recovery_deferrals,server_cooldown_remaining_ms)}
  $root=[string]$h.data_dir
  if ($null -ne $h.profiles) { $profiles=@(Checked-Profiles $h.profiles -FromApi); $catalogFromApi=$true }
  $health.single_openai=($h.single_openai -eq $true)
  $health.migration_warning=SafeText $h.migration_warning
  $health.profiles=$profiles
  $health.shared_market_feeds=@($h.shared_market_feeds | Select-Object market,consumers,public_connections,received_ms)
} catch { $script:Problems.Add('Backend health unavailable; will also attempt readonly disk diagnostics') }
if ($root.StartsWith('\\?\')) { $root=$root.Substring(4) }
if ($root -notmatch '^[A-Za-z]:\\') { throw 'A local absolute Windows data directory is required. Use -DataDirectory.' }
if (!$catalogFromApi) {
  $catalogPath=Join-Path $root 'profiles\accounts.json'
  if (Test-Path -LiteralPath $catalogPath -PathType Leaf) {
    try {
      if ((Get-Item -LiteralPath $catalogPath).Length -gt 131072) { throw 'Public catalog exceeds limit' }
      $catalog=Get-Content -LiteralPath $catalogPath -Raw -Encoding utf8 | ConvertFrom-Json
      if ($catalog.schema -ne 1) { throw 'Unknown public catalog schema' }
      $profiles=@(Checked-Profiles $catalog.profiles)
    } catch { $script:Problems.Add('Account catalog unavailable; additional accounts may be missing') }
  }
}
$processes=@()
try {
  $processes=@(Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction Stop | Select-Object -ExpandProperty OwningProcess -Unique | ForEach-Object {
    $p=Get-Process -Id $_ -ErrorAction Stop
    [ordered]@{pid=$p.Id; name=$p.ProcessName; path=$p.Path; executable_sha256=$(if ($p.Path) { (Get-FileHash -LiteralPath $p.Path -Algorithm SHA256).Hash.ToLower() })}
  })
} catch { $script:Problems.Add('Listening process unavailable (backend stopped or access restricted)') }
for ($i=0; $i -lt $Samples; $i++) {
  Write-Host "Collecting read-only snapshot $($i+1)/$Samples ..."
  foreach ($profile in $profiles) { $captured.Add((Capture-Market $profile)) }
  if ($i -lt $Samples-1) { Start-Sleep -Seconds $IntervalSeconds }
}
$disk=@{}
try {
  if (-not ('CpaDiagnosticsSqlite' -as [type])) { Add-Type -Path (Join-Path $PSScriptRoot 'DiagnosticsSqlite.cs') }
  foreach ($profile in $profiles) {
    $market=[string]$profile.id
    $relative=if ($market -eq 'openai') { 'runtime\openai-inventory\live.sqlite' } else { "profiles\$market-live\runtime\inventory.sqlite" }
    $path=Join-Path $root $relative
    if (!(Test-Path -LiteralPath $path -PathType Leaf)) {
      $disk[$market]=@{available=$false; reason='ledger not found'}
      if ($profile.market -eq 'openai') { $disk[$market].entry_execution_stats=@{available=$false} }
      continue
    }
    $entry=[ordered]@{profile_id=$market; market=$profile.market; profile_label=(SafeText $profile.label); available=$true; readonly=$true; bytes=(Get-Item -LiteralPath $path).Length}
    try {
      $raw=@([CpaDiagnosticsSqlite]::State($path)); $state=if ($raw.Count) { $raw[0] | ConvertFrom-Json } else { $null }
      $entry.snapshot=Snapshot-View $state
      try {
        $transport=@([CpaDiagnosticsSqlite]::MarketTransport($path))
        $entry.market_transport=if ($transport.Count) { Transport-View ($transport[0] | ConvertFrom-Json) } else { @() }
      } catch { $script:Problems.Add("Market transport history unavailable: $market") }
      try { $entry.market_alerts=Read-MarketAlerts $path } catch { $entry.market_alerts_error='Market alert evidence unavailable'; $script:Problems.Add("Market alert query incomplete: $market") }
      try {
        $entry.one_time_notices=@([CpaDiagnosticsSqlite]::OneTimeNotices($path) | ForEach-Object {
          $parts=$_ -split "`t",3
          [ordered]@{incident_ref=(Ref $parts[0]); delivered_ms=$(if ($parts[1]) { [long]$parts[1] } else { $null }); queued=($parts[2] -eq '1')}
        })
      } catch { $script:Problems.Add("One-time notice evidence unavailable: $market") }
      if ($null -ne $state.pending) {
        try {
          # Explicit Int64 arithmetic avoids ambiguous Math.Max overload binding in PowerShell 5.1.
          $eventStart=[long]$state.pending.created_ms
          $eventFrom=[long]($eventStart-120000); if ($eventFrom -lt 0) { $eventFrom=[long]0 }
          $eventTo=[long]($eventStart+600000)
          $entry.operation_events=Read-Events -Path $path -From $eventFrom -To $eventTo
        }
        catch { $entry.operation_events_error='Window query incomplete or bounded timeout'; $entry.operation_events_error_type=$_.Exception.GetType().Name; $entry.operation_events_error_id=(SafeText $_.FullyQualifiedErrorId); $script:Problems.Add("Incident event window incomplete: $market") }
      }
      try { $entry.recent_events=Read-Events $path } catch { $entry.recent_events_error='Recent events incomplete or bounded timeout'; $entry.recent_events_error_type=$_.Exception.GetType().Name; $entry.recent_events_error_id=(SafeText $_.FullyQualifiedErrorId); $script:Problems.Add("Recent event query incomplete: $market") }
      if ($profile.market -eq 'openai') {
        try {
          $entry.parallel_entry_events=Read-Events -Path $path -ParallelEntry
          $entry.entry_timings=@(Recent-EntryTimings $entry.parallel_entry_events.events)
        }
        catch { $entry.parallel_entry_events_error='Parallel entry query incomplete or bounded timeout'; $script:Problems.Add("Parallel entry query incomplete: $market") }
      }
    } catch { $entry.error='Readonly ledger query failed'; $script:Problems.Add("Readonly ledger query failed: $market ($($_.Exception.GetType().Name))") }
    if ($profile.market -eq 'openai') {
      try { $entry.entry_execution_stats=Read-EntryStats $path }
      catch {
        $entry.entry_execution_stats=[ordered]@{available=$false}
        $script:Problems.Add("Historical entry statistics unavailable: $market")
      }
    }
    $disk[$market]=$entry
  }
} catch { $script:Problems.Add("System SQLite bridge unavailable ($($_.Exception.GetType().Name))") }
$clock=@{}
try {
  $pi=New-Object Diagnostics.ProcessStartInfo
  $pi.FileName=Join-Path $env:WINDIR 'System32\w32tm.exe'; $pi.Arguments='/query /status'; $pi.UseShellExecute=$false; $pi.RedirectStandardOutput=$true; $pi.CreateNoWindow=$true
  $p=[Diagnostics.Process]::Start($pi)
  try { if ($p.WaitForExit(3000)) { $clock.w32tm=SafeText $p.StandardOutput.ReadToEnd() } else { $p.Kill(); $clock.w32tm='Time status query timed out' } } finally { $p.Dispose() }
} catch { $clock.w32tm='Time service query unavailable' }
if (!$SkipNetwork) { $clock.public_references=@((Public-Clock 'https://api.hyperliquid.xyz/info'),(Public-Clock 'https://api.rh.lighter.xyz/')) }
$space=$null
try { $drive=New-Object IO.DriveInfo([IO.Path]::GetPathRoot($root)); $space=[ordered]@{available_bytes=$drive.AvailableFreeSpace; total_bytes=$drive.TotalSize} } catch {}
$report=[ordered]@{
  schema=1; tool_version='rc64'; generated_utc=[DateTimeOffset]::UtcNow.ToString('o'); read_only=$true
  health=$health; requested_data_dir=$DataDirectory; active_data_dir=$root; processes=$processes
  profiles=$profiles; observations=$captured.ToArray(); ledgers=$disk; clock=$clock; disk_space=$space; collection_problems=$script:Problems.ToArray()
  limits='Separate readonly observations. OPENAI entry_execution_stats uses all retained history in a separate snapshot with a 20 second timeout. Detail event queries allow 2 seconds. Parallel entries cover up to 120 rows from the last 65536 sequence numbers. Entry timings summarize up to 10 recent operations. Other detail event queries and fills cap at 120 rows each. Null means unavailable. No private keys, wallet addresses, CSRF, notification credentials or raw ledger/config files exported.'
}
$name='CPA-Diagnostics-'+(Get-Date -Format 'yyyyMMdd-HHmmss')+'-'+[guid]::NewGuid().ToString('N').Substring(0,6)
$tmp=Join-Path ([IO.Path]::GetTempPath()) $name
$zip=Join-Path $OutputDirectory ($name+'.zip')
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
  $json=$report | ConvertTo-Json -Depth 24 -Compress
  if ([Text.Encoding]::UTF8.GetByteCount($json) -gt 8388608) { throw 'Diagnostic bundle exceeds 8 MiB limit' }
  [IO.File]::WriteAllText((Join-Path $tmp 'report.json'),$json,(New-Object Text.UTF8Encoding($false)))
  $lines=@('多平台套利：只读诊断包','将整个 ZIP 发给排查人员，不需要再发送 data 或密钥。',"生成时间：$($report.generated_utc)","版本：$($health.version)","数据目录：$root",'')
  foreach ($o in $captured) { $lines+="$($o.profile_label) [$($o.profile_id)] $($o.market): available=$($o.available), loaded=$($o.loaded), status=$($o.snapshot.status), flags=$($o.flags -join ',')" }
  foreach ($profile in $profiles) {
    if ($profile.market -eq 'openai') {
      $lines+=@('',"$($profile.label) 开仓执行统计（含加仓，账本全部历史）")
      if ($disk[$profile.id].reason -eq 'ledger not found') { $lines+='未找到该账户账本。' }
      else { $lines+=@(EntryStats-Text ($disk[$profile.id].entry_execution_stats)) }
      $lines+=@(EntryTimings-Text ($disk[$profile.id].entry_timings))
      $lines+=''
    }
    $last=$captured | Where-Object { $_.profile_id -eq $profile.id -and $null -ne $_.pullback_diagnostics.current } | Select-Object -Last 1
    if ($null -eq $last) { continue }
    $diag=$last.pullback_diagnostics
    $lines+="$($last.profile_label) 回落加仓（北京时间） $(Pullback-Text $diag.current)"
    if ($null -ne $diag.last_interruption) { $lines+="最近中断 $(Pullback-Text $diag.last_interruption)" }
    if ($null -ne $diag.last_confirmed) { $lines+="最近确认（确认时间） $(Pullback-Text $diag.last_confirmed)" }
  }
  $lines+=@('','采集问题：')+$script:Problems.ToArray()+@('','此脚本没有执行启动、停止、平仓、重试、校时或修改账本。缺失数据会标记，不能把空值当作零仓位。')
  [IO.File]::WriteAllLines((Join-Path $tmp '说明.txt'),[string[]]$lines,(New-Object Text.UTF8Encoding($true)))
  Compress-Archive -LiteralPath (Join-Path $tmp 'report.json'),(Join-Path $tmp '说明.txt') -DestinationPath $zip
  Write-Host "DONE: $zip"
  Write-Host 'Send this ZIP. No trading or ledger changes were requested.'
} finally { Remove-Item -LiteralPath $tmp -Recurse -Force }
