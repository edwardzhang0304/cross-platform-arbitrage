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
    function Get-SyntheticHash([string]$Path) {
        $stream=[IO.File]::Open($Path,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::ReadWrite)
        try { return (Get-FileHash -InputStream $stream).Hash }
        finally { $stream.Dispose() }
    }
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
        # Keep a synthetic connection open, as the old process would. The
        # latest row is in WAL, not in the immutable main file.
        Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
[assembly: DefaultDllImportSearchPaths(DllImportSearchPath.System32)]
public static class CpaSyntheticWal {
    [DllImport("winsqlite3.dll", CallingConvention=CallingConvention.Cdecl)]
    static extern int sqlite3_open_v2(byte[] path, out IntPtr db, int flags, IntPtr vfs);
    [DllImport("winsqlite3.dll", CallingConvention=CallingConvention.Cdecl)]
    static extern int sqlite3_exec(IntPtr db,string sql,IntPtr cb,IntPtr data,IntPtr error);
    [DllImport("winsqlite3.dll", CallingConvention=CallingConvention.Cdecl)]
    public static extern int sqlite3_close(IntPtr db);
    public static int Open(string path,out IntPtr db) {
        return sqlite3_open_v2(System.Text.Encoding.UTF8.GetBytes(path+"\0"),out db,2,IntPtr.Zero);
    }
    public static void Execute(IntPtr db,string sql) {
        if(sqlite3_exec(db,sql,IntPtr.Zero,IntPtr.Zero,IntPtr.Zero)!=0) throw new Exception("Fixture SQL failed");
    }
}
'@
        $db=[IntPtr]::Zero
        try {
            if ([CpaSyntheticWal]::Open($file,[ref]$db) -ne 0) { throw 'Synthetic WAL unavailable' }
            [CpaSyntheticWal]::Execute($db,'PRAGMA journal_mode=WAL; UPDATE state SET body=''{"schema":2}''')
            $walHash=Get-SyntheticHash "$file-wal"
            $current=Read-CpaSuspendedState $tmp 'anth'
            if ($current.schema -ne 2 -or (Get-SyntheticHash "$file-wal") -ne $walHash -or
                (Get-SyntheticHash $file) -ne $hash) { throw 'Read missed or altered committed WAL data' }
            [CpaSyntheticWal]::Execute($db,'BEGIN IMMEDIATE')
            $busy=$false
            try { $null=Read-CpaSuspendedState $tmp 'anth' } catch { $busy=$true }
            if (!$busy) { throw 'Suspension mid-write was accepted' }
            [CpaSyntheticWal]::Execute($db,'ROLLBACK')
        } finally {
            if ($db -ne [IntPtr]::Zero) { $null=[CpaSyntheticWal]::sqlite3_close($db) }
        }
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
function Read-Host([string]$Prompt) {
    $script:questions++
    if ($scenario -eq 'rc58ParallelWrongQuantity') { return '0.0060' }
    if ($scenario -eq 'rc58ParallelCancelled') { return '' }
    return '0.0100'
}
function Get-Process([int]$Id) {
    $script:polled++
    $threads=@(
        @{ThreadState=[Diagnostics.ThreadState]::Wait;WaitReason=[Diagnostics.ThreadWaitReason]::Suspended}
        @{ThreadState=[Diagnostics.ThreadState]::Wait;WaitReason=[Diagnostics.ThreadWaitReason]::Suspended})
    $ticks=1
    if ($scenario -eq 'rc38OtherProcess') { $ticks=2 }
    if ($scenario -eq 'rc38Mixed') { $threads[1].WaitReason=[Diagnostics.ThreadWaitReason]::Executive }
    if ($scenario -eq 'rc38NoThreads') { $threads=@() }
    if ($scenario -eq 'rc38Resumed' -and $script:polled -ge 2) { $threads[1].ThreadState=[Diagnostics.ThreadState]::Running }
    return [pscustomobject]@{Path=$exe;StartTime=@{Ticks=$ticks};Threads=$threads}
}
function Read-CpaDormantState([string]$Root,[string]$Id,[bool]$Configured) {
    if ($scenario -eq 'rc38DormantChanged' -and $script:polled) { $fixture.dormant.stop_requested=$false }
    if ($scenario -eq 'rc43RetiredDormant' -and $Id -eq 'openai') { return $fixture.firstDormant }
    return $fixture.dormant
}
function Read-CpaCatalog([string]$Root) {
    if ($scenario -in 'rc38CatalogMissing','rc43CatalogMissing','rc44CatalogMissing','rc45CatalogMissing','rc46CatalogMissing','rc47CatalogMissing','rc48CatalogMissing','rc49CatalogMissing','rc50CatalogMissing','rc51CatalogMissing','rc52CatalogMissing','rc53CatalogMissing','rc54CatalogMissing','rc55CatalogMissing','rc56CatalogMissing','rc57CatalogMissing','rc58CatalogMissing','rc59CatalogMissing','rc60CatalogMissing','rc61CatalogMissing','rc62CatalogMissing','rc63CatalogMissing') { return $null }
    if ($singleFixture) {
        if ($scenario -in 'rc44CatalogChanged','rc45CatalogChanged','rc46CatalogChanged','rc47CatalogChanged','rc48CatalogChanged','rc49CatalogChanged','rc50CatalogChanged','rc51CatalogChanged','rc52CatalogChanged','rc53CatalogChanged','rc54CatalogChanged','rc55CatalogChanged','rc56CatalogChanged','rc57CatalogChanged','rc58CatalogChanged','rc59CatalogChanged','rc60CatalogChanged','rc61CatalogChanged','rc62CatalogChanged','rc63CatalogChanged' -and $script:round -eq 2) { $fixture.catalog[2].id='p-'+('2'*32) }
        return [pscustomobject]@{schema=1;profiles=$fixture.catalog}
    }
    $profiles=$fixture.health.profiles | ConvertTo-Json | ConvertFrom-Json
    if ($scenario -eq 'rc38CatalogChanged') { $profiles[2].id='p-'+('2'*32) }
    if ($scenario -eq 'rc43CatalogChanged' -and $script:round -eq 2) { $profiles[2].id='p-'+('2'*32) }
    if ($scenario -eq 'rc43CatalogTier') { $profiles[2].capital_multiplier=1 }
    if ($scenario -eq 'rc43CatalogReordered') { $profiles=@($profiles[1],$profiles[2],$profiles[0]) }
    return [pscustomobject]@{schema=1;profiles=$profiles}
}
function Read-CpaSuspendedState([string]$Root,[string]$Id) {
    $script:ledgerReads++
    if (!$script:polled -or $Root -ne $base) { throw 'Frozen ledger read at wrong time or path' }
    if ($scenario -eq 'rc38Locked') { throw 'Locked database fixture' }
    if ($Id -eq 'openai') {
        $s=$fixture.replies[0].data.view.snapshot
        if ($scenario -eq 'rc38Restarted') { $s.status='running' }
        return $s
    }
    if ($Id -ne $extra) { throw 'Unexpected frozen ledger' }
    $s=$fixture.replies[2].data.view.snapshot
    switch ($scenario) {
        'rc58ParallelWalRepair' { $s.pending.repair_attempt++ }
        'rc58ParallelWalPrice' { $s.pending.first.limit='1800.2' }
        'rc58ParallelWalTerminal' { $s.pending.first_terminal=$true }
        'rc58Parallel' {
            # A read-only retry can advance between sampling and suspension.
            $s.pending.parallel_close.observed_ms++
            $s.pending.repair_retry_after_ms++
        }
        'rc38AttemptStarted' { $s.pending.repair_terminal=$false }
        'rc38RepairChanged' { $s.pending.repair.limit='1416.8' }
        'rc38NewFill' { $s.fills | Add-Member -NotePropertyName another -NotePropertyValue @{order_id='different'} }
        'rc38NewOwner' { $s.config.lighter_account='different' }
        'rc38Cleared' { $s.pending=$null; $s.status='stopped'; $s.positions[1].units=14000; $s.lots=@($s.lots[0..13]) }
        'rc38NewRetry' { $s.pending.repair_attempt++ }
        'rc38OtherLot' { $s.lots[0].id='replaced' }
    }
    return $s
}
function Read-CpaLocal([string]$Route) {
    if ($script:polled) { throw 'Cannot use HTTP on a suspended process' }
    if ($Route -eq '/health') { $script:round++; return $fixture.health }
    if ($singleFixture -and $Route -ne "/api/accounts/$extra/inventory") { throw 'Retired account route unavailable in single-account mode' }
    $index=switch ($Route) {
        '/api/openai-inventory' { 0 }
        '/api/anth-inventory' { 1 }
        "/api/accounts/$extra/inventory" { 2 }
        default { throw 'Unexpected endpoint' }
    }
    $reply=$fixture.replies[$index]
    if ($script:round -eq 2 -and $index -eq 2 -and $scenario -eq 'change') { $reply.data.view.snapshot.sequence++ }
    if ($script:round -eq 2 -and $scenario -eq 'rc58ParallelMoved') { $reply.data.view.accounts[0].position_units++ }
    if ($null -ne $reply.data.view -and $script:round -eq 2 -and $scenario -ne 'frozen') {
        foreach ($a in $reply.data.view.accounts) { $a.observed_ms=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() }
    }
    return $reply
}

function New-Fixture {
    $build=@{version='0.2.0-rc.36';runtime='live';dirty=$false}
    if ($scenario -eq 'tail37') { $build.version='0.2.0-rc.37' }
    if ($scenario -like 'rc38*') {
        $build.version='0.2.0-rc.38'; $build.target='x86_64-pc-windows-msvc'
        $build.source_commit='594e693baa4f5dace671c20dbabb49f62b6856e9'
    }
    if ($scenario -like 'rc39*') {
        $build.version='0.2.0-rc.39'; $build.target='x86_64-pc-windows-msvc'
        $build.source_commit='a1351b4b104c0c7f58759150f13b1c40f7fc7df9'
    }
    if ($scenario -like 'rc40*') {
        $build.version='0.2.0-rc.40'; $build.target='x86_64-pc-windows-msvc'
        $build.source_commit='8929b630e7763ad4186401fec260a2785dd43aa2'
    }
    if ($scenario -like 'rc41*') {
        $build.version='0.2.0-rc.41'; $build.target='x86_64-pc-windows-msvc'
        $build.source_commit='a95e61339df3a8665f82568f325cd4122e1a9da4'
    }
    if ($scenario -like 'rc42*') {
        $build.version='0.2.0-rc.42'; $build.target='x86_64-pc-windows-msvc'
        $build.source_commit='89bccf9c856269311f8992738548bf29d4328e91'
    }
    if ($scenario -like 'rc43*') {
        $build.version='0.2.0-rc.43'; $build.target='x86_64-pc-windows-msvc'
        $build.source_commit='0885f1640b2c031ea8d91c6e1f68c2eefa9f4381'
    }
    if ($scenario -like 'rc63*') {
        $build.version='0.2.0-rc.63'; $build.target='x86_64-pc-windows-msvc'
        $build.strategy_core_sha256='155c71edb3fa01ea0e23ae519bb11f9a0511126f7765e982ebc6b781049fd85d'
        $build.source_commit='b157f997c29b6242233d161c12c1d1a5ee2ed198'
    }
    if ($scenario -like 'rc62*') {
        $build.version='0.2.0-rc.62'; $build.target='x86_64-pc-windows-msvc'
        $build.strategy_core_sha256='a9fc92a75a3b313cba378546db879b09c939ef5fce100dd2f710d0bd699a2719'
        $build.source_commit='babd6412a6591d4dd4a594e8ec4abc92602f79c9'
    }
    if ($scenario -like 'rc61*') {
        $build.version='0.2.0-rc.61'; $build.target='x86_64-pc-windows-msvc'
        $build.strategy_core_sha256='00abe191ec7d7e30b97cba0378c9aaa1fb17078f7a6ac1c7f91236b674825d30'
        $build.source_commit='458f31e8037d6e7698c6a20c6a0d1abbd9795436'
    }
    if ($scenario -like 'rc60*') {
        $build.version='0.2.0-rc.60'; $build.target='x86_64-pc-windows-msvc'
        $build.strategy_core_sha256='4e489302cd9ba866a82912b236d5e890af03dd2e3313f55da13dc20218cda9d2'
        $build.source_commit='19c4ea74aaed8fa45a6f3bd0e087738d44201d13'
    }
    if ($scenario -like 'rc59*') {
        $build.version='0.2.0-rc.59'; $build.target='x86_64-pc-windows-msvc'
        $build.strategy_core_sha256='cc3fe4e13fbe977e3a3cd0f34274e33c38eb5ebdcfc1a71629028a853c3941d6'
        $build.source_commit='ea957b64ab310a334cdc50f8c99bd20955fd4f5f'
    }
    if ($scenario -like 'rc58*') {
        $build.version='0.2.0-rc.58'; $build.target='x86_64-pc-windows-msvc'
        $build.strategy_core_sha256='a842643f0d1e317a623f9c8daef69e3d16f55baf4fff799364afef859661f433'
        $build.source_commit='1451a2bf2b5acb80d9c82a80426012be35663886'
    }
    if ($scenario -like 'rc57*') {
        $build.version='0.2.0-rc.57'; $build.target='x86_64-pc-windows-msvc'
        $build.strategy_core_sha256='a0bbb4b4e1e39b2aa64f615cde3393719b95585a9a183ff507425cc5eae99a2a'
        $build.source_commit='06985d9a2ad18d18709af029d08ec3dacefc77b7'
    }
    if ($scenario -like 'rc56*') {
        $build.version='0.2.0-rc.56'; $build.target='x86_64-pc-windows-msvc'
        $build.strategy_core_sha256='a4cb1226388b2cf61e7e2f510e5319b0dda9ea313de64c17cfb41215fa477e08'
        $build.source_commit='b758335245045ebc09e758fe3dfddf44adfa5378'
    }
    if ($scenario -like 'rc55*') {
        $build.version='0.2.0-rc.55'; $build.target='x86_64-pc-windows-msvc'
        $build.strategy_core_sha256='b0f212195fe9bd952f3226d858117200446eb5c1cfcb7f52a64bc928c66104a5'
        $build.source_commit='5c25c42b107f6a79fd2c6dce99bc14bc80515f2a'
    }
    if ($scenario -like 'rc54*') {
        $build.version='0.2.0-rc.54'; $build.target='x86_64-pc-windows-msvc'
        $build.strategy_core_sha256='aa1d9947fee8764f778b7bce8c64b128a60a918d47f84f694a5178b7e9e585de'
        $build.source_commit='0dfc30c78d0aa3ee93fd41e756bcfdf2c7bbb5dd'
    }
    if ($scenario -like 'rc53*') {
        $build.version='0.2.0-rc.53'; $build.target='x86_64-pc-windows-msvc'
        $build.strategy_core_sha256='52263ea3dde02b04b338a372b7dd7bd0cd34a4e8df2cb17e964fd01004ad7085'
        $build.source_commit='71f963138b7088bed2323d8044679a439b01c0e8'
    }
    if ($scenario -like 'rc52*') {
        $build.version='0.2.0-rc.52'; $build.target='x86_64-pc-windows-msvc'
        $build.strategy_core_sha256='6e9aebbe0c08101e4525a1bf12c80ef96a0cdd7af9d18330d22964fd7b81aa2e'
        $build.source_commit='7aa9d61c6e024accaecac0d939c514525af0942e'
    }
    if ($scenario -like 'rc51*') {
        $build.version='0.2.0-rc.51'; $build.target='x86_64-pc-windows-msvc'
        $build.strategy_core_sha256='eef5cff04a9ad030cca707bf961616203e3c39990a14fa689e36b4d712f0b750'
        $build.source_commit='fd2f156f8fb4f3ec30a5130c2070255bbf0b3fbc'
    }
    if ($scenario -like 'rc50*') {
        $build.version='0.2.0-rc.50'; $build.target='x86_64-pc-windows-msvc'
        $build.source_commit='792da2aad1bf34bda8f0e4d592a262fe18e9a03c'
    }
    if ($scenario -like 'rc49*') {
        $build.version='0.2.0-rc.49'; $build.target='x86_64-pc-windows-msvc'
        $build.source_commit='92ab8a67f0bc7a95049897a42f239aec63d8a76e'
    }
    if ($scenario -like 'rc48*') {
        $build.version='0.2.0-rc.48'; $build.target='x86_64-pc-windows-msvc'
        $build.source_commit='a1737c166519b454cf3614e933c83761e4881c4d'
    }
    if ($scenario -like 'rc47*') {
        $build.version='0.2.0-rc.47'; $build.target='x86_64-pc-windows-msvc'
        $build.source_commit='3297dd390f695e1fc5656ccd5dd2bb504d2aa897'
    }
    if ($scenario -like 'rc46*') {
        $build.version='0.2.0-rc.46'; $build.target='x86_64-pc-windows-msvc'
        $build.source_commit='bc9b3c32f7beaae38daa5dcdb8a400fe0a0ade9f'
    }
    if ($scenario -like 'rc45*') {
        $build.version='0.2.0-rc.45'; $build.target='x86_64-pc-windows-msvc'
        $build.source_commit='d3c49dc7770ef2bcb677bbcb0976539752ee0fcb'
    }
    if ($scenario -like 'rc44*') {
        $build.version='0.2.0-rc.44'; $build.target='x86_64-pc-windows-msvc'
        $build.source_commit='10d063e6c07b7d2975f681fd6fb65cdf7e032c60'
    }
    $profiles=@(
        @{id='openai';market='openai';mode='live';capital_multiplier=1}
        @{id='anth';market='anth';mode='live';capital_multiplier=1}
        @{id=$extra;market='openai';mode='live';capital_multiplier=10}
    )
    $health=@{application='openai-paired-trader';build=$build;version=$build.version;profiles=$profiles;data_dir=$base}
    if ($singleFixture) {
        $health.single_openai=$true; $health.migration_warning=$null
        $health.profiles=@($profiles[2])
    }
    $replies=@()
    $now=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
    foreach ($item in $profiles) {
        $cfg=@{mode='live';account_max_age_ms=3000;auto_neutralize=$true;lighter_account='L';entropy_account='E'}
        $s=@{schema=1;config=$cfg;sequence=2;instance_id='fixture';status='stopped';reason='';paused=$true
             stop_requested=$true;resume_after_recovery=$false;close_requested=$false;stop_after_close=$false
             direction='lighter_short';lots=@(@{id='original';units=1000;level=1});pending=$null
             positions=@(@{units=-1000},@{units=1000});fills=@{}
             emergency_exit=@{completed_ms=222;flat_confirmed_ms=222;remaining_units=@(0,0);accounting_error='';prior=@();orders=@(@{terminal=$true})}}
        if ($item.id -eq $extra) {
            $cfg.capital_multiplier=10
            if ($singleFixture) { $s.deferred_rules_recovery=$false }
            if (($scenario -notmatch '^rc(?:4[3-9]|5[0-9]|6[0-3])' -or $scenario -in 'rc43Tail','rc44Tail','rc45Tail','rc46Tail','rc47Tail','rc48Tail','rc49Tail','rc50Tail','rc51Tail','rc52Tail','rc53Tail','rc54Tail','rc55Tail','rc56Tail','rc57Tail','rc58Tail','rc59Tail','rc60Tail','rc61Tail','rc62Tail','rc63Tail') -and
                $scenario -notin 'clean','rc38Clean','rc39Clean','rc39Build','rc39Target','rc40Clean','rc40Build','rc40Target','rc40Running','rc40Dirty',
                'rc41Clean','rc41Build','rc41Target','rc41Running','rc41Dirty',
                'rc42Clean','rc42Build','rc42Target','rc42Running','rc42Dirty') {
                if ($scenario -like 'rc38*') { $s.deferred_rules_recovery=$true }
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
                if ($scenario -like 'rc38*') {
                    # Synthetic 15-group case from the inherited 0.007 discrepancy.
                    $s.lots=@(@{id='original';units=1000;level=1})
                    foreach ($n in 2..14) { $s.lots+=@{id="paired-$n";units=1000;level=$n} }
                    $s.lots+=@{id='tail';units=70;level=22}; $p.level=22
                    $s.positions[0].units=-14000; $s.positions[1].units=14070
                    $s.automatic_entry_pause=@{active=$true;cause='funding'}
                    $p.recovery_slippage_bps=2
                }
            }
        }
        if ($item.id -eq 'openai' -and $scenario -match '^rc4[0-3]' -and $scenario -ne 'rc43OldPair') {
            $s.lots=@(); $s.positions=@(@{units=0},@{units=0})
        }
        if ($item.id -eq 'anth') {
            $s.lots=@(); $cfg.market='anth'; $s.positions=@(@{units=0},@{units=0})
            $dormant=$s
        }
        $view=@{snapshot=$s;submission_enabled=$false;order_lookup_note='';accounts=@(
            @{venue='lighter';account='L';authenticated=$true;open_orders=0;position_units=$s.positions[0].units;observed_ms=($now-500)}
            @{venue='entropy';account='E';authenticated=$true;open_orders=0;position_units=$s.positions[1].units;observed_ms=($now-500)})}
        if ($item.id -eq 'anth' -and $scenario -ne 'rc43AllLoaded') { $view=$null }
        $policy=@{minimum_order_failure='wait_for_legal_verified_close';unknown_order_action='lookup_only'}
        $replies+=@{ok=$true;data=@{profile=$item;data_dir=$base;configured=$true;live_build=$true;vault_exists=$true;startup_failure=$null;build=$build;view=$view;csrf='synthetic-private';residual_recovery_version=5;recovery_policy=$policy}}
        if ($item.id -eq $extra -and $scenario -like 'rc58Parallel*') {
            $replies[-1].data.residual_recovery_version=6
            $policy.openai_trailing_exit=@{dispatch='parallel_ioc'}
            $s.status='needs_attention'
            $s.reason='平仓回报待核对，仅查原单，不重复发单。Lighter: invalid parallel close receipt'
            $s.positions[1].units=840
            $view.accounts[0].position_units=-900
            $view.accounts[1].position_units=840
            $t=$now-720000
            $s.pending=@{
                id='openai-fixture-2';action='close';level=1;created_ms=($t-300);first_venue='lighter'
                requested_units=160;close_lot_id='original';close_allocations=@(@{lot_id='original';units=160})
                first_terminal=$false;hedge_terminal=$true;repair_terminal=$false;failed=$false
                unwind_hedge_terminal=$false;align_close_terminal=$false;repair_attempt=0;recovery_slippage_bps=0
                repair_retry_after_ms=($now+2100);parallel_close=@{observed_ms=($now-900)}
                first_value='0';hedge_value='272000';first_filled=0;hedge_filled=160;repair_filled=0
                align_close_filled=0;unwind_hedge_filled=0;profit_slippage_bps=1
                first=@{id='openai-fixture-2-v2-first';venue='lighter';side='buy';units=160;limit='1800.10'
                    reduce_only=$true;created_ms=$t;expires_ms=($t+5000);signed_expires_ms=($t+599000)}
                hedge=@{id='openai-fixture-2-v2-hedge';venue='entropy';side='sell';units=160;limit='1699.80'
                    reduce_only=$true;created_ms=$t;expires_ms=($t+5000);signed_expires_ms=$null}
            }
            $s.fills['Entropy:abc']=@{order_id=$s.pending.hedge.id;venue='entropy';side='sell';units=160;price='1700'}
        }
    }
    if ($null -eq $replies[1].data.view) {
        $replies[1].data.startup_failure=@{operation='launch';issue=@{message='historical dormant account failure'}}
    }
    return (@{health=$health;catalog=$profiles;dormant=$dormant;replies=$replies} | ConvertTo-Json -Depth 18 -Compress | ConvertFrom-Json)
}

$cases=[ordered]@{
    clean={}; tail={}; tail37={}; frozen={}; change={}; replacement={}
    rc58Parallel={}; rc58ParallelWrongQuantity={}; rc58ParallelCancelled={}; rc58ParallelMoved={}
    rc58ParallelWalRepair={}; rc58ParallelWalPrice={}; rc58ParallelWalTerminal={}
    rc58ParallelRunning={ $state.stop_requested=$false }
    rc58ParallelSubmits={ $view.submission_enabled=$true }
    rc58ParallelUnconfirmed={ $state.pending.hedge_terminal=$false }
    rc58ParallelOtherReason={ $state.reason='lookup timed out' }
    rc58ParallelLive={ $state.pending.first.signed_expires_ms=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()+10000 }
    rc58ParallelWrongSize={ $state.pending.close_allocations[0].units=200 }
    rc58ParallelMissingFirstValue={ $state.pending.first_value=$null }
    rc58ParallelWrongHedgeValue={ $state.pending.hedge_value='0' }
    rc58ParallelNotLookingUp={ $state.pending.repair_retry_after_ms=$null }
    rc58ParallelWrongOrder={ $state.pending.first.id='other' }
    rc58ParallelWrongSide={ $state.pending.first.side='sell' }
    rc58ParallelRepair={ $state.pending | Add-Member -NotePropertyName align_close -NotePropertyValue $state.pending.first }
    rc58ParallelOpen={ $view.accounts[0].open_orders=1 }
    rc58ParallelStale={ $view.accounts[1].observed_ms-=10000 }
    rc58ParallelWrongHedge={ $view.accounts[1].position_units-- }
    rc58ParallelNoFill={ $view.accounts[0].position_units=$state.positions[0].units }
    rc58ParallelTooMuch={ $view.accounts[0].position_units=-100 }
    rc58ParallelForeignFill={ $state.fills.'Entropy:abc'.order_id='other' }
    rc58ParallelPolicy={ $fixture.replies[2].data.recovery_policy.unknown_order_action='retry' }
    rc44Clean={}; rc44Tail={}; rc44CatalogMissing={}; rc44CatalogChanged={}
    rc44Flat={
        $state.PSObject.Properties.Remove('emergency_exit')
        $state.lots=@()
        foreach ($i in 0,1) { $state.positions[$i].units=0; $view.accounts[$i].position_units=0 }
    }
    rc44CatalogReordered={
        # Legacy profiles may omit their default capital tier.
        foreach ($i in 0,1) { $fixture.catalog[$i].PSObject.Properties.Remove('capital_multiplier') }
        $fixture.catalog=@($fixture.catalog[2],$fixture.catalog[1],$fixture.catalog[0])
    }
    rc44CatalogTier={ $fixture.catalog[2].capital_multiplier=1 }
    rc44CatalogRetiredMissing={ $fixture.catalog[0].id='anth' }
    rc44CatalogRetiredTier={ $fixture.catalog[1].capital_multiplier=10 }
    rc44Build={ $fixture.health.build.source_commit='unknown' }
    rc44Target={ $fixture.health.build.target='aarch64-apple-darwin' }
    rc44Dirty={ $fixture.health.build.dirty=$true }
    rc44Multiple={ $fixture.health.profiles=$fixture.catalog }
    rc44Warning={ $fixture.health.migration_warning='review required' }
    rc44ProjectionMissing={ $fixture.health.single_openai=$false }
    rc44WrongTier={ $fixture.health.profiles[0].capital_multiplier=1 }
    rc44NotLoaded={ $fixture.replies[2].data.view=$null }
    rc44NoVault={ $fixture.replies[2].data.vault_exists=$false }
    rc44Running={ $state.status='running' }
    rc44Order={ $view.accounts[0].open_orders=1 }
    rc44Mismatch={ $view.accounts[1].position_units=10 }
    rc44Emergency={ $state.emergency_exit.orders[0].terminal=$false }
    rc44Deferred={ $state.deferred_rules_recovery=$true }
    rc43Clean={}; rc43Tail={}; rc43OldPair={}; rc43AllLoaded={}
    rc43RetiredDormant={
        $fixture | Add-Member -NotePropertyName firstDormant -NotePropertyValue $fixture.replies[0].data.view.snapshot
        $fixture.replies[0].data.view=$null
    }
    rc43Build={ $fixture.health.build.source_commit='unknown' }
    rc43Target={ $fixture.health.build.target='aarch64-apple-darwin' }
    rc43Running={ $state.status='running' }
    rc43Dirty={ $fixture.health.build.dirty=$true }
    rc43CatalogMissing={}; rc43CatalogTier={}; rc43CatalogChanged={}; rc43CatalogReordered={}
    rc43WrongMarket={ $fixture.health.profiles[2].market='anth' }
    rc43WrongTier={ $fixture.health.profiles[2].capital_multiplier=1 }
    rc43Ambiguous={ $fixture.health.profiles+=@([pscustomobject]@{id='p-'+('3'*32);market='openai';mode='live';capital_multiplier=10}) }
    rc43MissingSource={ $fixture.health.profiles=@($fixture.health.profiles[0],$fixture.health.profiles[1]) }
    rc43NoVault={ $fixture.replies[2].data.vault_exists=$false }
    rc43NotLoaded={ $fixture.replies[2].data.view=$null }
    rc43OldUnverified={ $fixture.replies[0].data.view.accounts[0].authenticated=$false }
    rc43OldOrder={ $fixture.replies[0].data.view.accounts[1].open_orders=1 }
    rc43OldMismatch={ $fixture.replies[0].data.view.accounts[1].position_units=10 }
    rc43OldEmergency={ $fixture.replies[0].data.view.snapshot.emergency_exit.orders[0].terminal=$false }
    rc43OldConfigMissing={ $fixture.replies[1].data.configured=$false }
    rc43OldDormantOrder={ $fixture.dormant.pending=@{action='open'} }
    rc43OldDormantRecovery={ $fixture.dormant | Add-Member -NotePropertyName deferred_rules_recovery -NotePropertyValue $true }
    rc43OldDormantPosition={ $fixture.dormant.positions[0].units=100 }
    rc42Clean={}; rc42Tail={}
    rc42Build={ $fixture.health.build.source_commit='unknown' }
    rc42Target={ $fixture.health.build.target='aarch64-apple-darwin' }
    rc42Running={ $state.status='running' }
    rc42Dirty={ $fixture.health.build.dirty=$true }
    rc41Clean={}; rc41Tail={}
    rc41Build={ $fixture.health.build.source_commit='unknown' }
    rc41Target={ $fixture.health.build.target='aarch64-apple-darwin' }
    rc41Running={ $state.status='running' }
    rc41Dirty={ $fixture.health.build.dirty=$true }
    rc40Clean={}; rc40Tail={}
    rc40Build={ $fixture.health.build.source_commit='unknown' }
    rc40Target={ $fixture.health.build.target='aarch64-apple-darwin' }
    rc40Running={ $state.status='running' }
    rc40Dirty={ $fixture.health.build.dirty=$true }
    rc39Clean={}; rc39Tail={}
    rc39Build={ $fixture.health.build.source_commit='unknown' }
    rc39Target={ $fixture.health.build.target='aarch64-apple-darwin' }
    rc38Clean={}; rc38Tail={}; rc38OtherProcess={}; rc38Mixed={}; rc38Resumed={}; rc38NoThreads={}
    rc38Locked={}; rc38Restarted={}; rc38DormantChanged={}; rc38AttemptStarted={}; rc38RepairChanged={}
    rc38CatalogChanged={}; rc38CatalogMissing={}
    rc38NewFill={}; rc38NewOwner={}; rc38Cleared={}; rc38NewRetry={}; rc38OtherLot={}
    rc38NoDeferred={ $state.deferred_rules_recovery=$false }
    rc38FirstActive={ $fixture.replies[0].data.view.snapshot.stop_requested=$false }
    rc38Unknown={ $view.order_lookup_note='unknown order' }
    rc38Policy={ $fixture.replies[2].data.recovery_policy.minimum_order_failure='other' }
    rc38Build={ $fixture.health.build.source_commit='unknown' }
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
# Exercise the full single-account suite on every permitted single-account build.
foreach ($name in @($cases.Keys)) {
    if ($name -like 'rc44*') {
        foreach ($prefix in 'rc45','rc46','rc47','rc48','rc49','rc50','rc51','rc52','rc53','rc54','rc55','rc56','rc57','rc58','rc59','rc60','rc61','rc62','rc63') { $cases.Add(($prefix + $name.Substring(4)), $cases[$name]) }
    }
}
$cases.Add('rc45WrongCommit', { $fixture.health.build.source_commit='10d063e6c07b7d2975f681fd6fb65cdf7e032c60' })
$cases.Add('rc46WrongCommit', { $fixture.health.build.source_commit='d3c49dc7770ef2bcb677bbcb0976539752ee0fcb' })
# The earlier rc46 candidate predates the approved entry guards and slot accounting.
$cases.Add('rc46EarlierCandidate', { $fixture.health.build.source_commit='ad0bd28527d1b95de15a7231cbd30d46e791f9f6' })
$cases.Add('rc46CommitArray', { $fixture.health.build.source_commit=@($fixture.health.build.source_commit,'another') })
$cases.Add('rc47WrongCommit', { $fixture.health.build.source_commit='bc9b3c32f7beaae38daa5dcdb8a400fe0a0ade9f' })
$cases.Add('rc47CommitArray', { $fixture.health.build.source_commit=@($fixture.health.build.source_commit,'another') })
$cases.Add('rc47TargetArray', { $fixture.health.build.target=@($fixture.health.build.target,'another') })
$cases.Add('rc48WrongCommit', { $fixture.health.build.source_commit='3297dd390f695e1fc5656ccd5dd2bb504d2aa897' })
$cases.Add('rc48CommitArray', { $fixture.health.build.source_commit=@($fixture.health.build.source_commit,'another') })
$cases.Add('rc48TargetArray', { $fixture.health.build.target=@($fixture.health.build.target,'another') })
$cases.Add('rc49WrongCommit', { $fixture.health.build.source_commit='a1737c166519b454cf3614e933c83761e4881c4d' })
$cases.Add('rc49CommitArray', { $fixture.health.build.source_commit=@($fixture.health.build.source_commit,'another') })
$cases.Add('rc49TargetArray', { $fixture.health.build.target=@($fixture.health.build.target,'another') })
$cases.Add('rc50WrongCommit', { $fixture.health.build.source_commit='92ab8a67f0bc7a95049897a42f239aec63d8a76e' })
$cases.Add('rc50CommitArray', { $fixture.health.build.source_commit=@($fixture.health.build.source_commit,'another') })
$cases.Add('rc50TargetArray', { $fixture.health.build.target=@($fixture.health.build.target,'another') })
$cases.Add('rc51WrongCommit', { $fixture.health.build.source_commit='792da2aad1bf34bda8f0e4d592a262fe18e9a03c' })
$cases.Add('rc51CommitArray', { $fixture.health.build.source_commit=@($fixture.health.build.source_commit,'another') })
$cases.Add('rc51TargetArray', { $fixture.health.build.target=@($fixture.health.build.target,'another') })
$cases.Add('rc51WrongCore', { $fixture.health.build.strategy_core_sha256='0'*64 })
$cases.Add('rc51CoreArray', { $fixture.health.build.strategy_core_sha256=@($fixture.health.build.strategy_core_sha256,'another') })
$cases.Add('rc52WrongCommit', { $fixture.health.build.source_commit='fd2f156f8fb4f3ec30a5130c2070255bbf0b3fbc' })
$cases.Add('rc52CommitArray', { $fixture.health.build.source_commit=@($fixture.health.build.source_commit,'another') })
$cases.Add('rc52TargetArray', { $fixture.health.build.target=@($fixture.health.build.target,'another') })
$cases.Add('rc52WrongCore', { $fixture.health.build.strategy_core_sha256='0'*64 })
$cases.Add('rc52CoreArray', { $fixture.health.build.strategy_core_sha256=@($fixture.health.build.strategy_core_sha256,'another') })
$cases.Add('rc53WrongCommit', { $fixture.health.build.source_commit='7aa9d61c6e024accaecac0d939c514525af0942e' })
$cases.Add('rc53CommitArray', { $fixture.health.build.source_commit=@($fixture.health.build.source_commit,'another') })
$cases.Add('rc53TargetArray', { $fixture.health.build.target=@($fixture.health.build.target,'another') })
$cases.Add('rc53WrongCore', { $fixture.health.build.strategy_core_sha256='0'*64 })
$cases.Add('rc53CoreArray', { $fixture.health.build.strategy_core_sha256=@($fixture.health.build.strategy_core_sha256,'another') })
$cases.Add('rc54WrongCommit', { $fixture.health.build.source_commit='71f963138b7088bed2323d8044679a439b01c0e8' })
$cases.Add('rc54CommitArray', { $fixture.health.build.source_commit=@($fixture.health.build.source_commit,'another') })
$cases.Add('rc54TargetArray', { $fixture.health.build.target=@($fixture.health.build.target,'another') })
$cases.Add('rc54WrongCore', { $fixture.health.build.strategy_core_sha256='0'*64 })
$cases.Add('rc54CoreArray', { $fixture.health.build.strategy_core_sha256=@($fixture.health.build.strategy_core_sha256,'another') })
$cases.Add('rc55WrongCommit', { $fixture.health.build.source_commit='0dfc30c78d0aa3ee93fd41e756bcfdf2c7bbb5dd' })
$cases.Add('rc55CommitArray', { $fixture.health.build.source_commit=@($fixture.health.build.source_commit,'another') })
$cases.Add('rc55TargetArray', { $fixture.health.build.target=@($fixture.health.build.target,'another') })
$cases.Add('rc55WrongCore', { $fixture.health.build.strategy_core_sha256='0'*64 })
$cases.Add('rc55CoreArray', { $fixture.health.build.strategy_core_sha256=@($fixture.health.build.strategy_core_sha256,'another') })
$cases.Add('rc56WrongCommit', { $fixture.health.build.source_commit='5c25c42b107f6a79fd2c6dce99bc14bc80515f2a' })
$cases.Add('rc56CommitArray', { $fixture.health.build.source_commit=@($fixture.health.build.source_commit,'another') })
$cases.Add('rc56TargetArray', { $fixture.health.build.target=@($fixture.health.build.target,'another') })
$cases.Add('rc56WrongCore', { $fixture.health.build.strategy_core_sha256='0'*64 })
$cases.Add('rc56CoreArray', { $fixture.health.build.strategy_core_sha256=@($fixture.health.build.strategy_core_sha256,'another') })
$cases.Add('rc57WrongCommit', { $fixture.health.build.source_commit='b758335245045ebc09e758fe3dfddf44adfa5378' })
$cases.Add('rc57CommitArray', { $fixture.health.build.source_commit=@($fixture.health.build.source_commit,'another') })
$cases.Add('rc57TargetArray', { $fixture.health.build.target=@($fixture.health.build.target,'another') })
$cases.Add('rc57WrongCore', { $fixture.health.build.strategy_core_sha256='0'*64 })
$cases.Add('rc57CoreArray', { $fixture.health.build.strategy_core_sha256=@($fixture.health.build.strategy_core_sha256,'another') })
$cases.Add('rc58WrongCommit', { $fixture.health.build.source_commit='06985d9a2ad18d18709af029d08ec3dacefc77b7' })
$cases.Add('rc58CommitArray', { $fixture.health.build.source_commit=@($fixture.health.build.source_commit,'another') })
$cases.Add('rc58TargetArray', { $fixture.health.build.target=@($fixture.health.build.target,'another') })
$cases.Add('rc58WrongCore', { $fixture.health.build.strategy_core_sha256='0'*64 })
$cases.Add('rc58CoreArray', { $fixture.health.build.strategy_core_sha256=@($fixture.health.build.strategy_core_sha256,'another') })
$cases.Add('rc59WrongCommit', { $fixture.health.build.source_commit='1451a2bf2b5acb80d9c82a80426012be35663886' })
$cases.Add('rc59CommitArray', { $fixture.health.build.source_commit=@($fixture.health.build.source_commit,'another') })
$cases.Add('rc59TargetArray', { $fixture.health.build.target=@($fixture.health.build.target,'another') })
$cases.Add('rc59WrongCore', { $fixture.health.build.strategy_core_sha256='0'*64 })
$cases.Add('rc59CoreArray', { $fixture.health.build.strategy_core_sha256=@($fixture.health.build.strategy_core_sha256,'another') })
$cases.Add('rc59UnfinishedEntry', { $state.pending=@{action='open'} })
$cases.Add('rc60WrongCommit', { $fixture.health.build.source_commit='ea957b64ab310a334cdc50f8c99bd20955fd4f5f' })
$cases.Add('rc60CommitArray', { $fixture.health.build.source_commit=@($fixture.health.build.source_commit,'another') })
$cases.Add('rc60TargetArray', { $fixture.health.build.target=@($fixture.health.build.target,'another') })
$cases.Add('rc60WrongCore', { $fixture.health.build.strategy_core_sha256='0'*64 })
$cases.Add('rc60CoreArray', { $fixture.health.build.strategy_core_sha256=@($fixture.health.build.strategy_core_sha256,'another') })
$cases.Add('rc60UnfinishedEntry', { $state.pending=@{action='open'} })
$cases.Add('rc61WrongCommit', { $fixture.health.build.source_commit='19c4ea74aaed8fa45a6f3bd0e087738d44201d13' })
$cases.Add('rc61CommitArray', { $fixture.health.build.source_commit=@($fixture.health.build.source_commit,'another') })
$cases.Add('rc61TargetArray', { $fixture.health.build.target=@($fixture.health.build.target,'another') })
$cases.Add('rc61WrongCore', { $fixture.health.build.strategy_core_sha256='0'*64 })
$cases.Add('rc61CoreArray', { $fixture.health.build.strategy_core_sha256=@($fixture.health.build.strategy_core_sha256,'another') })
$cases.Add('rc61UnfinishedEntry', { $state.pending=@{action='open'} })
$cases.Add('rc61UnfinishedClose', { $state.pending=@{action='close'} })
$cases.Add('rc61EntryPauseOnly', {
    $state.status='paused_entries'
    $state.paused=$false
    $state.stop_requested=$false
    $state | Add-Member -NotePropertyName automatic_entry_pause -NotePropertyValue @{active=$true;cause='funding'}
})
$cases.Add('rc61StoppedMissingCollateral', {
    $view.accounts[0] | Add-Member -NotePropertyName entry_margin -NotePropertyValue @{reported_available='600';collateral=$null;isolated_only=$true}
})
$cases.Add('rc63WrongCommit', { $fixture.health.build.source_commit='babd6412a6591d4dd4a594e8ec4abc92602f79c9' })
$cases.Add('rc63WrongCore', { $fixture.health.build.strategy_core_sha256='a9fc92a75a3b313cba378546db879b09c939ef5fce100dd2f710d0bd699a2719' })
$cases.Add('rc62WrongCommit', { $fixture.health.build.source_commit='458f31e8037d6e7698c6a20c6a0d1abbd9795436' })
$cases.Add('rc62WrongCore', { $fixture.health.build.strategy_core_sha256='00abe191ec7d7e30b97cba0378c9aaa1fb17078f7a6ac1c7f91236b674825d30' })
foreach ($suffix in 'CommitArray','TargetArray','CoreArray','UnfinishedEntry','UnfinishedClose','EntryPauseOnly','StoppedMissingCollateral') {
    $cases.Add(('rc62' + $suffix), $cases[('rc61' + $suffix)])
    $cases.Add(('rc63' + $suffix), $cases[('rc61' + $suffix)])
}
foreach ($prefix in 'rc61','rc62','rc63') {
    $cases.Add(($prefix+'UnresolvedCompletion'), {
        $state.pending=@{action='open'; parallel_entry=@{completion=@{units=100};completion_terminal=$false}}
    })
    $cases.Add(($prefix+'UnresolvedRollback'), {
        $state.pending=@{action='open'; parallel_entry=@{rollback=$true};repair_terminal=$false}
    })
}
foreach ($scenario in $cases.Keys) {
    $singleFixture=$scenario -match '^rc(?:4[4-9]|5[0-9]|6[0-3])'
    $script:round=0; $script:reads=0; $script:polled=0; $script:ledgerReads=0; $script:questions=0
    $fixture=New-Fixture
    $view=$fixture.replies[2].data.view
    $state=$view.snapshot
    & $cases[$scenario]
    $pass=$scenario -in 'clean','tail','tail37','rc38Clean','rc38Tail','rc39Clean','rc40Clean','rc41Clean','rc42Clean','rc43Clean','rc43CatalogReordered','rc43RetiredDormant','rc43AllLoaded','rc44Clean','rc44Flat','rc44CatalogReordered','rc45Clean','rc45Flat','rc45CatalogReordered','rc46Clean','rc46Flat','rc46CatalogReordered','rc47Clean','rc47Flat','rc47CatalogReordered','rc48Clean','rc48Flat','rc48CatalogReordered','rc49Clean','rc49Flat','rc49CatalogReordered','rc50Clean','rc50Flat','rc50CatalogReordered','rc51Clean','rc51Flat','rc51CatalogReordered','rc52Clean','rc52Flat','rc52CatalogReordered','rc53Clean','rc53Flat','rc53CatalogReordered','rc54Clean','rc54Flat','rc54CatalogReordered','rc55Clean','rc55Flat','rc55CatalogReordered','rc56Clean','rc56Flat','rc56CatalogReordered','rc57Clean','rc57Flat','rc57CatalogReordered','rc58Clean','rc58Flat','rc58CatalogReordered','rc58Parallel','rc59Clean','rc59Flat','rc59CatalogReordered','rc60Clean','rc60Flat','rc60CatalogReordered','rc61Clean','rc61Flat','rc61CatalogReordered','rc61StoppedMissingCollateral','rc62Clean','rc62Flat','rc62CatalogReordered','rc62StoppedMissingCollateral','rc63Clean','rc63Flat','rc63CatalogReordered','rc63StoppedMissingCollateral'
    try { $out=Invoke-CpaUpgradeCheck 6>$null } catch {
        if ($pass) { Write-Host "$scenario $script:CpaPhase $script:CpaBlocker"; throw }
        if ($scenario -like 'rc58ParallelWal*' -and $script:ledgerReads -ne 1) { throw "Missed suspended check for $scenario" }
        if ($scenario -like 'rc58Parallel*' -and $scenario -notlike 'rc58ParallelWal*' -and $script:polled) { throw "Reached suspension too early in $scenario" }
        if ($scenario -in 'rc38Mixed','rc38NoThreads','rc38OtherProcess','rc38NoDeferred','rc38FirstActive','rc38Unknown','rc38Policy','rc38Build' -and $script:ledgerReads) {
            throw "Reached suspended ledger read too early in $scenario"
        }
        continue
    }
    $suspended=$scenario -in 'rc38Tail','rc58Parallel'
    $expectedCount=if ($singleFixture) { 1 } else { 3 }
    $expectedLoaded=if ($scenario -eq 'rc43RetiredDormant' -or $singleFixture) { 1 } elseif ($scenario -eq 'rc43AllLoaded') { 3 } else { 2 }
    if (!$pass -or $out.Count -ne $expectedCount -or $out.Loaded -ne $expectedLoaded -or $out.TailCount -ne [int]($scenario -in 'tail','tail37','rc38Tail','rc58Parallel') -or
        $out.Suspended -ne $suspended -or $script:ledgerReads -ne ($expectedLoaded*[int]$suspended) -or ($script:polled -gt 0) -ne $suspended -or
        $script:questions -ne [int]($scenario -eq 'rc58Parallel') -or
        ($out | ConvertTo-Json) -match 'synthetic-private') { throw "Unexpected handoff result in $scenario" }
}
Write-Output "$($cases.Count) offline upgrade checks passed."
