# Offline fixtures. No exchange credentials, network access or real process discovery.
$ErrorActionPreference='Stop'
if ($env:OS -eq 'Windows_NT' -and $PSVersionTable.PSEdition -ne 'Desktop') {
    & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $PSCommandPath
    if ($LASTEXITCODE) { throw 'Windows PowerShell upgrade check regression failed' }
    return
}
. (Join-Path $PSScriptRoot 'Check-Upgrade.ps1')

# Exercise the Windows SQLite reader before substituting the in-memory account.
if ($env:OS -eq 'Windows_NT') {
    $tmp=Join-Path ([IO.Path]::GetTempPath()) ('cpa-check-'+[guid]::NewGuid().ToString()+'-模拟')
    $dir=Join-Path $tmp 'profiles\anth-live\runtime'
    $file=Join-Path $dir 'inventory.sqlite'
    try {
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
        @'
import json, sqlite3, sys
db=sqlite3.connect(sys.argv[1])
db.execute("pragma journal_mode=wal")
db.execute("create table state(id integer primary key,body text)")
db.execute("insert into state values (1,?)",(json.dumps({"schema":1}),))
db.commit()
db.close()
'@ | python - $file
        if ($LASTEXITCODE) { throw 'Synthetic SQLite setup failed' }
        $hash=(Get-FileHash -LiteralPath $file).Hash
        $row=Read-CpaDormantState $tmp 'anth' $true
        if ($row.schema -ne 1 -or (Get-FileHash -LiteralPath $file).Hash -ne $hash -or
            @(Get-ChildItem -LiteralPath $dir -Force).Count -ne 1) { throw 'Reader modified the offline ledger' }
        [IO.File]::WriteAllBytes("$file-wal",[byte[]]@(1,2))
        $blocked=$false
        try { $null=Read-CpaDormantState $tmp 'anth' $true } catch { $blocked=$true }
        if (!$blocked) { throw 'Uncheckpointed WAL accepted' }
        if ((Get-CpaRoot ("\\?\"+$tmp)) -ne $tmp) { throw 'Verbatim Windows path mismatch' }
    } finally {
        if (Test-Path -LiteralPath $tmp) { Remove-Item -LiteralPath $tmp -Recurse -Force }
    }
} else {
    function Get-CpaRoot([string]$Path) { return $Path }
}

$extra='p-'+('4'*32)
$exe=Join-Path $PSScriptRoot 'Cross-Platform-Arbitrage.exe'
$base=Join-Path $PSScriptRoot 'data'
function Get-CpaListener {
    $script:reads++
    $number=if ($scenario -eq 'replacement' -and $script:reads -ge 3) { 2 } else { 1 }
    return [pscustomobject]@{Pid=$number; Path=$exe; Started=1}
}
function Start-Sleep([int]$Milliseconds) {}
function Read-CpaDormantState([string]$Root,[string]$Id,[bool]$Configured) { return $fixture.dormant }
function Read-CpaLocal([string]$Route) {
    if ($Route -eq '/health') { $script:round++; return $fixture.health }
    $index=switch ($Route) {
        '/api/openai-inventory' { 0 }
        '/api/anth-inventory' { 1 }
        "/api/accounts/$extra/inventory" { 2 }
        default { throw 'Unexpected endpoint' }
    }
    $reply=$fixture.replies[$index]
    if ($script:round -eq 2 -and $index -eq 2 -and $scenario -eq 'change') { $reply.data.view.snapshot.sequence++ }
    if ($null -ne $reply.data.view -and $script:round -eq 2 -and $scenario -ne 'frozen') {
        foreach ($a in $reply.data.view.accounts) { $a.observed_ms=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() }
    }
    return $reply
}

function New-Fixture {
    $build=@{version='0.2.0-rc.36';runtime='live';dirty=$false}
    $profiles=@(
        @{id='openai';market='openai';mode='live';capital_multiplier=1}
        @{id='anth';market='anth';mode='live';capital_multiplier=1}
        @{id=$extra;market='openai';mode='live';capital_multiplier=10}
    )
    $health=@{application='openai-paired-trader';build=$build;version=$build.version;profiles=$profiles;data_dir=$base}
    $replies=@()
    $now=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
    foreach ($item in $profiles) {
        $cfg=@{mode='live';account_max_age_ms=3000;auto_neutralize=$true;lighter_account='L';entropy_account='E'}
        $s=@{schema=1;config=$cfg;sequence=2;instance_id='fixture';status='stopped';reason='';paused=$true
             stop_requested=$true;resume_after_recovery=$false;close_requested=$false;stop_after_close=$false
             direction='lighter_short';lots=@(@{id='original';units=1000;level=1});pending=$null
             positions=@(@{units=-1000},@{units=1000});fills=@{}
             emergency_exit=@{completed_ms=222;flat_confirmed_ms=222;remaining_units=@(0,0);accounting_error=''}}
        if ($item.id -eq $extra) {
            $cfg.capital_multiplier=10
            if ($scenario -ne 'clean') {
                $s.status='needs_attention'
                $s.reason='residual could not be neutralized within protected execution; manual attention required'
                $s.lots+=@{id='tail';units=70;level=2}
                $s.positions[1].units=1070
                $p=@{action='close';id='openai-fixture-2';level=2;first_venue='lighter';requested_units=70
                    first_terminal=$true;hedge_terminal=$true;repair_terminal=$true;failed=$true;repair_attempt=0
                    repair_retry_after_ms=678;first_value='101687.60';first_filled=70;hedge_filled=0;repair_filled=0;align_close_filled=0;unwind_hedge_filled=0
                    close_lot_id='tail';close_allocations=@(@{lot_id='tail';units=70})
                    recovery_wait_reason='"Order must have minimum value of $10. asset=200000"'}
                foreach ($name in 'first','hedge','repair') {
                    $r=@{id="openai-fixture-2-v2-$name";venue='entropy';side='sell';units=70;limit='1415.7168';reduce_only=$true;expires_ms=123}
                    if ($name -eq 'first') { $r.limit='1452.825268'; $r.venue='lighter'; $r.side='buy'; $r.signed_expires_ms=456 }
                    $p[$name]=$r
                }
                $s.pending=$p
                $s.fills['Lighter:abc']=@{order_id=$p.first.id;venue='lighter';side='buy';units=70;price='1452.68'}
            }
        }
        $view=@{snapshot=$s;submission_enabled=$false;accounts=@(
            @{venue='lighter';account='L';authenticated=$true;open_orders=0;position_units=$s.positions[0].units;observed_ms=($now-500)}
            @{venue='entropy';account='E';authenticated=$true;open_orders=0;position_units=$s.positions[1].units;observed_ms=($now-500)})}
        if ($item.id -eq 'anth') {
            $s.lots=@(); $cfg.market='anth'; $s.positions=@(@{units=0},@{units=0})
            $dormant=$s; $view=$null
        }
        $replies+=@{ok=$true;data=@{profile=$item;data_dir=$base;configured=$true;live_build=$true;vault_exists=$true;startup_failure=$null;build=$build;view=$view;csrf='synthetic-private'}}
    }
    $replies[1].data.startup_failure=@{operation='launch';issue=@{message='historical dormant account failure'}}
    return (@{health=$health;dormant=$dormant;replies=$replies} | ConvertTo-Json -Depth 18 -Compress | ConvertFrom-Json)
}

$cases=[ordered]@{
    clean={}; tail={}; frozen={}; change={}; replacement={}
    active={ $fixture.replies[0].data.view.snapshot.stop_requested=$false }
    paused={ $state.paused=$false }
    running={ $state.status='running' }
    unknown={ $state.pending.recovery_wait_reason='network timeout' }
    noRetry={ $state.pending.repair_retry_after_ms=$null }
    alreadyBooked={ $state | Add-Member -NotePropertyName closed_lot_allocations -NotePropertyValue ([pscustomobject]@{'openai-fixture-2'=@()}) }
    wrongPrice={ $state.pending.repair.limit='1428.55' }
    badValue={ $state.pending.first_value='100000' }
    wrongSide={ $state.pending.hedge.side='buy' }
    wrongQuantity={ $state.pending.repair.units=80 }
    wrongOwner={ $state.pending.close_allocations[0].lot_id='original' }
    badFill={ $state.fills.'Lighter:abc'.units=60 }
    notTerminal={ $state.pending.first_terminal=$false }
    unresolved={ $state.pending.repair_terminal=$false }
    notReducing={ $state.pending.repair.reduce_only=$false }
    open={ $state.pending.action='open' }
    exposure={ $state.positions[1].units=1060; $view.accounts[1].position_units=1060 }
    mismatch={ $view.accounts[0].position_units=-1010 }
    stale={ $view.accounts[1].observed_ms=1 }
    order={ $view.accounts[1].open_orders=1 }
    unauthenticated={ $view.accounts[0].authenticated=$false }
    emergency={ $state.emergency_exit.completed_ms=$null }
    dormantOrder={ $fixture.dormant.pending=$state.pending }
    dormantPosition={ $fixture.dormant.lots=$state.lots }
    unsafeId={ $fixture.health.profiles[2].id='../fixture' }
    dirty={ $fixture.health.build.dirty=$true }
    duplicate={ $fixture.health.profiles[1].id='openai' }
    missing={ $fixture.replies[1].data.PSObject.Properties.Remove('view') }
    empty={ $fixture.replies[2].data.view=$null; $fixture.dormant=$null }
}
foreach ($scenario in $cases.Keys) {
    $script:round=0; $script:reads=0
    $fixture=New-Fixture
    $view=$fixture.replies[2].data.view
    $state=$view.snapshot
    & $cases[$scenario]
    $pass=$scenario -in 'clean','tail'
    try { $out=Invoke-CpaUpgradeCheck } catch {
        if ($pass) { Write-Host "$scenario $script:CpaPhase $script:CpaBlocker"; throw }
        continue
    }
    if (!$pass -or $out.Count -ne 3 -or $out.Loaded -ne 2 -or $out.TailCount -ne [int]($scenario -eq 'tail') -or
        ($out | ConvertTo-Json) -match 'synthetic-private') { throw "Unexpected handoff result in $scenario" }
}
Write-Output "$($cases.Count) offline upgrade checks passed."
