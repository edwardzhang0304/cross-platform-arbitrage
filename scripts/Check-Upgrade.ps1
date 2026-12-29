# Read-only Windows handoff check. Never call a trading/control endpoint or write to data.
[CmdletBinding()]
param([ValidateRange(1024,65535)][int]$Port=18794)
$ErrorActionPreference='Stop'

function Assert-CpaCheck([bool]$Valid,[string]$Message) {
    if (!$Valid) { $script:CpaBlocker=$Message; throw 'Upgrade check failed' }
}
function Test-CpaInteger($Value) { return ($Value -is [int] -or $Value -is [long]) }
function Test-CpaSingleUpgrade([string]$Version) { return $Version -cin @('0.2.0-rc.40','0.2.0-rc.41','0.2.0-rc.42','0.2.0-rc.43','0.2.0-rc.44','0.2.0-rc.45','0.2.0-rc.46','0.2.0-rc.47','0.2.0-rc.48','0.2.0-rc.49','0.2.0-rc.50','0.2.0-rc.51','0.2.0-rc.52','0.2.0-rc.53','0.2.0-rc.54','0.2.0-rc.55','0.2.0-rc.56','0.2.0-rc.57','0.2.0-rc.58','0.2.0-rc.59','0.2.0-rc.60','0.2.0-rc.61','0.2.0-rc.62','0.2.0-rc.63') }
function Test-CpaSingleHost([string]$Version) { return $Version -cin @('0.2.0-rc.44','0.2.0-rc.45','0.2.0-rc.46','0.2.0-rc.47','0.2.0-rc.48','0.2.0-rc.49','0.2.0-rc.50','0.2.0-rc.51','0.2.0-rc.52','0.2.0-rc.53','0.2.0-rc.54','0.2.0-rc.55','0.2.0-rc.56','0.2.0-rc.57','0.2.0-rc.58','0.2.0-rc.59','0.2.0-rc.60','0.2.0-rc.61','0.2.0-rc.62','0.2.0-rc.63') }
function Read-CpaLocal([string]$Route) {
    $req=[Net.HttpWebRequest]::Create("http://127.0.0.1:$Port$Route")
    $req.Method='GET'; $req.Proxy=$null; $req.AllowAutoRedirect=$false
    $req.Timeout=5000; $req.ReadWriteTimeout=5000
    $res=$req.GetResponse()
    try {
        Assert-CpaCheck ([int]$res.StatusCode -eq 200) '旧后台没有返回有效结果。'
        $reader=New-Object IO.StreamReader($res.GetResponseStream(),[Text.Encoding]::UTF8)
        try {
            $raw=$reader.ReadToEnd()
            Assert-CpaCheck ($raw.Length -le 33554432) '账户资料超出检查容量。'
            return ($raw | ConvertFrom-Json)
        } finally { $reader.Dispose() }
    } finally { $res.Dispose() }
}
function Get-CpaListener {
    $tcp=@(Get-NetTCPConnection -State Listen -LocalPort $Port -ErrorAction Stop)
    $workers=@(Get-Process -Name 'Cross-Platform-Arbitrage' -ErrorAction Stop)
    Assert-CpaCheck ($tcp.Count -eq 1 -and $tcp[0].LocalAddress -eq '127.0.0.1' -and
        $workers.Count -eq 1 -and $workers[0].Id -eq $tcp[0].OwningProcess) '请只保留一个旧后台，并检查本机端口。'
    $worker=$workers[0]
    Assert-CpaCheck ($worker.Path -match '^[A-Za-z]:\\' -and [IO.Path]::GetFileName($worker.Path) -ieq 'Cross-Platform-Arbitrage.exe') '无法确认旧程序路径。'
    return [pscustomobject]@{Pid=$worker.Id; Path=$worker.Path; Started=$worker.StartTime.Ticks}
}
function Get-CpaRoot([string]$Path) {
    if ($Path.StartsWith('\\?\')) { $Path=$Path.Substring(4) }
    Assert-CpaCheck ($Path -match '^[A-Za-z]:\\') '旧后台没有返回本机 data 目录。'
    return [IO.Path]::GetFullPath($Path).TrimEnd('\')
}

function Get-CpaLedgerPath([string]$Root,[string]$Id) {
    $relative=if ($Id -eq 'openai') { 'runtime\openai-inventory\live.sqlite' } else { "profiles\$Id-live\runtime\inventory.sqlite" }
    return Join-Path $Root $relative
}
function Read-CpaDormantState([string]$Root,[string]$Id,[bool]$Configured) {
    $path=Get-CpaLedgerPath $Root $Id
    if (!(Test-Path -LiteralPath $path -PathType Leaf)) {
        Assert-CpaCheck (!$Configured) '未加载账户缺少账本，无法确认已停止。'
        return $null
    }
    # A normal SQLite read-only connection can create WAL sidecars. This reader is
    # exclusively for *unloaded* accounts with no outstanding journal. Keep the
    # main file shared for readers only and reject any uncheckpointed write.
    if (!('CpaDormantLedger' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Text;
using System.Runtime.InteropServices;
[assembly: DefaultDllImportSearchPaths(DllImportSearchPath.System32)]
public static class CpaDormantLedger {
    const string Dll="winsqlite3.dll";
    [DllImport(Dll,CallingConvention=CallingConvention.Cdecl)] static extern int sqlite3_open_v2(byte[] p,out IntPtr db,int flags,IntPtr vfs);
    [DllImport(Dll,CallingConvention=CallingConvention.Cdecl)] static extern int sqlite3_prepare_v2(IntPtr db,byte[] sql,int n,out IntPtr stmt,IntPtr tail);
    [DllImport(Dll,CallingConvention=CallingConvention.Cdecl)] static extern int sqlite3_step(IntPtr stmt);
    [DllImport(Dll,CallingConvention=CallingConvention.Cdecl)] static extern IntPtr sqlite3_column_text16(IntPtr stmt,int col);
    [DllImport(Dll,CallingConvention=CallingConvention.Cdecl)] static extern int sqlite3_column_bytes16(IntPtr stmt,int col);
    [DllImport(Dll,CallingConvention=CallingConvention.Cdecl)] static extern int sqlite3_finalize(IntPtr stmt);
    [DllImport(Dll,CallingConvention=CallingConvention.Cdecl)] static extern int sqlite3_close(IntPtr db);
    public static string Read(string path) {
        using(var guard=File.Open(path, FileMode.Open, FileAccess.Read, FileShare.Read)) {
            foreach(var ext in new[]{"-wal","-journal"}) {
                var f=new FileInfo(path+ext);
                if(f.Exists && f.Length!=0) throw new InvalidDataException();
            }
            IntPtr db=IntPtr.Zero,stmt=IntPtr.Zero;
            try {
                byte[] uri=Encoding.UTF8.GetBytes(new Uri(path).AbsoluteUri+"?mode=ro&immutable=1\0");
                byte[] sql=Encoding.UTF8.GetBytes("SELECT body FROM state WHERE id=1\0");
                if(sqlite3_open_v2(uri,out db,0x41,IntPtr.Zero)!=0 ||
                   sqlite3_prepare_v2(db,sql,-1,out stmt,IntPtr.Zero)!=0 ||
                   sqlite3_step(stmt)!=100) throw new InvalidDataException();
                var ptr=sqlite3_column_text16(stmt,0);
                int bytes=sqlite3_column_bytes16(stmt,0);
                if(ptr==IntPtr.Zero || bytes<=0 || bytes>33554432) throw new InvalidDataException();
                return Marshal.PtrToStringUni(ptr,bytes/2);
            } finally {
                if(stmt!=IntPtr.Zero) sqlite3_finalize(stmt);
                if(db!=IntPtr.Zero) sqlite3_close(db);
            }
        }
    }
}
'@
    }
    return ([CpaDormantLedger]::Read($path) | ConvertFrom-Json)
}

# rc38 and rc58 persist order intents in SQLite before dispatch. The HTTP
# snapshot can lag this commit. While all old threads are suspended, read through the
# existing WAL, never immutable=1 or just the main file. Reject a suspension
# mid-write, mid-checkpoint or mid-recovery (SQLite WAL-index locks 120..122).
function Read-CpaSuspendedState([string]$Root,[string]$Id) {
    $path=Get-CpaLedgerPath $Root $Id
    $script:CpaBlocker='无法只读核对挂起的账本，可能正有写入或文件被锁定。'
    Assert-CpaCheck ((Test-Path -LiteralPath $path -PathType Leaf) -and
        (Test-Path -LiteralPath "$path-wal" -PathType Leaf) -and
        !(Test-Path -LiteralPath "$path-journal")) $script:CpaBlocker
    if (!('CpaDiagnosticsSqlite' -as [type])) { Add-Type -Path (Join-Path $PSScriptRoot 'DiagnosticsSqlite.cs') }
    $guard=[IO.File]::Open("$path-shm",[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::ReadWrite)
    try {
        Assert-CpaCheck ($guard.Length -ge 136) $script:CpaBlocker
        $guard.Lock(120,3)
        $rows=[CpaDiagnosticsSqlite]::State($path)
        Assert-CpaCheck ($rows.Length -eq 1) $script:CpaBlocker
        return ($rows[0] | ConvertFrom-Json)
    } finally { $guard.Dispose() }
}

function Test-CpaSuspended($Worker) {
    $p=Get-Process -Id $Worker.Pid -ErrorAction Stop
    Assert-CpaCheck ($p.StartTime.Ticks -eq $Worker.Started -and $p.Path -ceq $Worker.Path) '旧进程身份已改变。'
    $threads=$p.Threads
    if (!$threads.Count) { return $false }
    foreach ($thread in $threads) {
        if ($thread.ThreadState -ne [Diagnostics.ThreadState]::Wait -or
            $thread.WaitReason -ne [Diagnostics.ThreadWaitReason]::Suspended) { return $false }
    }
    return $true
}

function Test-CpaTail($State,$Lots,[long]$Total,[long]$Step,[int]$Sign) {
    $p=$State.pending
    $bad='存在其他未完成操作，或无法证明历史尾单已明确拒绝。'
    Assert-CpaCheck ($State.status -ceq 'needs_attention' -and
        $State.reason -ceq 'residual could not be neutralized within protected execution; manual attention required' -and
        $State.config.auto_neutralize -is [bool] -and $State.config.auto_neutralize -and
        (Test-CpaInteger $p.repair_retry_after_ms) -and $p.repair_retry_after_ms -gt 0 -and
        ($null -eq $State.closed_lot_allocations -or $null -eq $State.closed_lot_allocations.PSObject.Properties[$p.id]) -and
        $p.action -ceq 'close' -and $p.first_venue -ceq 'lighter' -and
        $p.id -ceq "openai-$($State.instance_id)-$($State.sequence)" -and
        $p.recovery_wait_reason -cmatch '^"?Order must have minimum value of \$10\. asset=[0-9]+"?\z' -and
        $null -eq $p.entry_hedge_retry -and $null -eq $p.align_close -and $null -eq $p.unwind_hedge -and
        $null -eq $p.quote_wait_started_ms -and $null -eq $State.recovery_after_ms) $bad
    foreach ($flag in @('failed','first_terminal','hedge_terminal','repair_terminal')) {
        Assert-CpaCheck ($p.$flag -is [bool] -and $p.$flag) $bad
    }
    foreach ($key in @('hedge_filled','repair_filled','align_close_filled','unwind_hedge_filled','repair_attempt')) {
        Assert-CpaCheck ((Test-CpaInteger $p.$key) -and $p.$key -eq 0) $bad
    }
    $qty=$p.requested_units
    Assert-CpaCheck ((Test-CpaInteger $qty) -and $qty -gt 0 -and $qty -lt $Total -and $qty % $Step -eq 0 -and
        (Test-CpaInteger $p.first_filled) -and $qty -eq $p.first_filled -and
        $p.close_allocations -is [array] -and $p.close_allocations.Count -eq 1 -and
        $Lots.ContainsKey($p.close_lot_id) -and $p.close_allocations[0].lot_id -ceq $p.close_lot_id -and
        (Test-CpaInteger $p.close_allocations[0].units) -and $p.close_allocations[0].units -eq $qty -and $Lots[$p.close_lot_id].units -eq $qty -and
        $Lots[$p.close_lot_id].level -eq $p.level) $bad
    $firstSide=if ($Sign -lt 0) { 'buy' } else { 'sell' }
    $otherSide=if ($Sign -lt 0) { 'sell' } else { 'buy' }
    $now=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
    foreach ($name in @('first','hedge','repair')) {
        $r=$p.$name
        $venue=if ($name -eq 'first') { 'lighter' } else { 'entropy' }
        $side=if ($name -eq 'first') { $firstSide } else { $otherSide }
        Assert-CpaCheck ($r.id -ceq "$($p.id)-v2-$name" -and $r.venue -ceq $venue -and $r.side -ceq $side -and
            $r.limit -cmatch '^[0-9]+(\.[0-9]+)?\z' -and [decimal]$r.limit -gt 0 -and
            $r.reduce_only -is [bool] -and $r.reduce_only -and (Test-CpaInteger $r.units) -and $r.units -eq $qty -and
            (Test-CpaInteger $r.expires_ms) -and $r.expires_ms -gt 0 -and $r.expires_ms -lt $now -and
            ($null -eq $r.signed_expires_ms -or ((Test-CpaInteger $r.signed_expires_ms) -and $r.signed_expires_ms -lt $now))) $bad
    }
    # Match MarketPair::protected_price: Entropy uses at most 5 significant digits
    # and 3 decimals. Only the historical sub-minimum request may be handed off.
    $price=[decimal]::Parse([string]$p.repair.limit,[cultureinfo]::InvariantCulture)
    $digits=([decimal]::Floor($price)).ToString([cultureinfo]::InvariantCulture).Length
    $scale=[decimal][Math]::Pow(10,[Math]::Min(3,[Math]::Max(0,5-$digits)))
    $wire=if ($otherSide -eq 'buy') { [decimal]::Floor($price*$scale)/$scale } else { [decimal]::Ceiling($price*$scale)/$scale }
    Assert-CpaCheck ($wire -gt 0 -and $wire*$qty -lt 10*1000*$Step) $bad
    $actual=0L; $value=[decimal]0
    foreach ($property in $State.fills.PSObject.Properties) {
        $f=$property.Value
        if ($f.order_id -ceq $p.id -or ($f.order_id -is [string] -and $f.order_id.StartsWith("$($p.id)-v2-"))) {
            Assert-CpaCheck ($f.order_id -ceq $p.first.id -and $f.venue -ceq 'lighter' -and $f.side -ceq $firstSide -and
                $f.price -cmatch '^[0-9]+(\.[0-9]+)?\z' -and [decimal]$f.price -gt 0 -and
                (Test-CpaInteger $f.units) -and $f.units -gt 0) $bad
            $actual+=$f.units
            $value+=[decimal]::Parse([string]$f.price,[cultureinfo]::InvariantCulture)*$f.units
        }
    }
    Assert-CpaCheck ($actual -eq $qty -and $value -eq [decimal]::Parse([string]$p.first_value,[cultureinfo]::InvariantCulture) -and $State.positions[0].units -eq $Sign*($Total-$qty) -and
        $State.positions[1].units -eq -$Sign*$Total) '单边差额与原平仓成交不符。'
    return $p.id
}

# rc58 could reject an entire partial market fill on a single price. Only
# hand off a stopped lookup-only parallel close, never a live repair. The
# operator's final fill check authorizes a handoff only. rc59 must still
# recover the exchange receipts by ID before it can change the ledger.
function Test-CpaParallelTail($s,$Lots,[long]$Total,[int]$Sign) {
    $bad='无法确认原平仓已进入只查单状态。请保留旧后台，核对诊断。'
    $p=$s.pending
    Assert-CpaCheck ($s.status -ceq 'needs_attention' -and
        $s.reason -ceq '平仓回报待核对，仅查原单，不重复发单。Lighter: invalid parallel close receipt' -and
        $s.config.auto_neutralize -is [bool] -and $s.config.auto_neutralize -and
        $p.action -ceq 'close' -and $p.first_venue -ceq 'lighter' -and
        $p.id -ceq "openai-$($s.instance_id)-$($s.sequence)" -and
        ($null -eq $s.closed_lot_allocations -or $null -eq $s.closed_lot_allocations.PSObject.Properties[$p.id]) -and
        (Test-CpaInteger $p.parallel_close.observed_ms) -and $null -eq $p.parallel_close.rejected_minimum -and
        (Test-CpaInteger $p.repair_retry_after_ms) -and $p.repair_retry_after_ms -eq $p.parallel_close.observed_ms+3000 -and
        $null -eq $p.minimum_recovery -and $null -eq $p.entry_hedge_retry -and $null -eq $p.repair -and
        $null -eq $p.align_close -and $null -eq $p.unwind_hedge -and $null -eq $s.recovery_after_ms) $bad
    foreach ($flag in 'failed','first_terminal','repair_terminal','align_close_terminal','unwind_hedge_terminal') {
        Assert-CpaCheck ($p.$flag -is [bool] -and !$p.$flag) $bad
    }
    foreach ($field in 'first_filled','repair_filled','align_close_filled','unwind_hedge_filled','repair_attempt','recovery_slippage_bps') {
        Assert-CpaCheck ((Test-CpaInteger $p.$field) -and $p.$field -eq 0) $bad
    }
    $qty=$p.requested_units
    Assert-CpaCheck ((Test-CpaInteger $qty) -and $qty -gt 0 -and $qty -lt $Total -and $qty % 10 -eq 0 -and
        $p.hedge_terminal -is [bool] -and $p.hedge_terminal -and (Test-CpaInteger $p.hedge_filled) -and $p.hedge_filled -eq $qty -and
        $p.close_allocations -is [array] -and $p.close_allocations.Count -eq 1 -and
        $Lots.ContainsKey($p.close_lot_id) -and $p.close_allocations[0].lot_id -ceq $p.close_lot_id -and
        (Test-CpaInteger $p.close_allocations[0].units) -and $p.close_allocations[0].units -eq $qty -and
        $Lots[$p.close_lot_id].units -ge $qty -and $s.positions[0].units -eq $Sign*$Total -and
        $s.positions[1].units -eq -$Sign*($Total-$qty) -and $p.first_value -cmatch '^0(\.0+)?\z' -and
        $p.hedge_value -cmatch '^[0-9]+(\.[0-9]+)?\z') $bad
    $now=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
    $buy=if ($Sign -lt 0) { 'first' } else { 'hedge' }
    foreach ($name in 'first','hedge') {
        $r=$p.$name
        $venue=if ($name -eq 'first') { 'lighter' } else { 'entropy' }
        $side=if ($name -eq $buy) { 'buy' } else { 'sell' }
        Assert-CpaCheck ($r.id -ceq "$($p.id)-v2-$name" -and $r.venue -ceq $venue -and $r.side -ceq $side -and
            $r.reduce_only -is [bool] -and $r.reduce_only -and (Test-CpaInteger $r.units) -and $r.units -eq $qty -and
            $r.limit -cmatch '^[0-9]+(\.[0-9]+)?\z' -and [decimal]$r.limit -gt 0 -and
            (Test-CpaInteger $r.created_ms) -and $r.created_ms -gt 0 -and $r.created_ms -eq $p.first.created_ms -and
            (Test-CpaInteger $r.expires_ms) -and $r.expires_ms -gt $r.created_ms -and $r.expires_ms -lt $now) $bad
    }
    Assert-CpaCheck ((Test-CpaInteger $p.first.signed_expires_ms) -and $p.first.signed_expires_ms -eq $p.first.created_ms+599000 -and
        $null -eq $p.hedge.signed_expires_ms -and $p.parallel_close.observed_ms -gt $p.first.signed_expires_ms -and
        $p.parallel_close.observed_ms -le $now) '请等待原单签名到期且旧程序再次查单后再检查。'
    $actual=0L; $value=[decimal]0
    foreach ($property in $s.fills.PSObject.Properties) {
        $f=$property.Value
        if ($f.order_id -ceq $p.id -or ($f.order_id -is [string] -and $f.order_id.StartsWith("$($p.id)-v2-"))) {
            Assert-CpaCheck ($f.order_id -ceq $p.hedge.id -and $f.venue -ceq 'entropy' -and $f.side -ceq $p.hedge.side -and
                (Test-CpaInteger $f.units) -and $f.units -gt 0 -and $f.units % 10 -eq 0 -and
                $f.price -cmatch '^[0-9]+(\.[0-9]+)?\z' -and [decimal]$f.price -gt 0) $bad
            $actual+=$f.units
            $value+=[decimal]::Parse([string]$f.price,[cultureinfo]::InvariantCulture)*$f.units
        }
    }
    Assert-CpaCheck ($actual -eq $qty -and $value -eq [decimal]::Parse([string]$p.hedge_value,[cultureinfo]::InvariantCulture)) $bad
    return $p.id
}

function Confirm-CpaFinalFill($Pending,[long]$Units) {
    $at=[DateTimeOffset]::FromUnixTimeMilliseconds($Pending.first.created_ms).ToLocalTime().ToString('yyyy-MM-dd HH:mm:ss')
    $amount=([decimal]$Pending.requested_units/10000).ToString('0.0000',[cultureinfo]::InvariantCulture)
    Write-Host "请核对两平台 OPENAI 订单历史。本机时间约 $at，每边委托 $amount 份。"
    Write-Host '仅当 Entropy 全部成交、Lighter 部分成交后已取消、两边均无挂单且未另行交易时继续。'
    $typed=Read-Host '请输入 Lighter 原单最终已成交份数（小数点用 .），不确定请直接按回车取消'
    Assert-CpaCheck ($typed -cmatch '^[0-9]+\.[0-9]{1,4}\z' -and
        [decimal]::Parse($typed,[cultureinfo]::InvariantCulture)*10000 -eq $Units) '输入与平台持仓变化不一致或已取消。'
}

function Get-CpaEvidence($Profile,$Reply,[string]$Root,[string]$Version,[long]$At) {
    $d=$Reply.data; $view=$d.view
    Assert-CpaCheck ($Reply.ok -is [bool] -and $Reply.ok -and $d.live_build -is [bool] -and $d.live_build -and
        $d.profile.id -ceq $Profile.id -and $d.profile.market -ceq $Profile.market -and
        $d.profile.capital_multiplier -eq $Profile.capital_multiplier -and $d.build.version -ceq $Version -and
        $d.build.runtime -ceq 'live' -and (Get-CpaRoot $d.data_dir) -ieq $Root -and
        $d.configured -is [bool] -and $null -ne $d.PSObject.Properties['view']) '账户和旧后台身份或数据目录不匹配。'
    if (Test-CpaSingleUpgrade $Version) {
        Assert-CpaCheck $d.configured '旧账户配置不完整，请核对原 data 目录。'
        if ($Profile.id -cnotin @('openai','anth')) {
            Assert-CpaCheck ($null -ne $view -and $d.vault_exists -is [bool] -and $d.vault_exists) '请在旧程序中加载 OPENAI 账户（原账号2）和原账本，停止交易后再检查。'
        }
    }
    if ($null -ne $view) {
        Assert-CpaCheck ($d.configured -and $null -eq $d.startup_failure -and $view.submission_enabled -is [bool] -and !$view.submission_enabled) '请先对每个运行中的账户点击“停止交易”。'
        $s=$view.snapshot
    } else {
        $s=Read-CpaDormantState $Root $Profile.id ($d.configured -or $d.vault_exists -or $null -ne $d.startup_failure)
        if ($null -eq $s -and !$d.configured -and $d.vault_exists -is [bool] -and !$d.vault_exists -and $null -eq $d.startup_failure) { return [pscustomobject]@{Key='unused';Tail=$false;Loaded=$false} }
    }
    $proof=Get-CpaLedgerProof $Profile $s $Version ($null -ne $view) $view $At
    if ($Version -ceq '0.2.0-rc.58' -and $proof.Tail) {
        Assert-CpaCheck ($d.residual_recovery_version -eq 6 -and $d.recovery_policy.unknown_order_action -ceq 'lookup_only' -and
            $d.recovery_policy.openai_trailing_exit.dispatch -ceq 'parallel_ioc' -and $view.order_lookup_note -ceq '') 'rc58 订单核对策略无法确认。'
    }
    if ($Version -ceq '0.2.0-rc.38' -and $proof.Tail) {
        Assert-CpaCheck ($d.residual_recovery_version -eq 5 -and
            $d.recovery_policy.minimum_order_failure -ceq 'wait_for_legal_verified_close' -and
            $d.recovery_policy.unknown_order_action -ceq 'lookup_only' -and
            $view.order_lookup_note -ceq '') '旧版修复策略或订单核对状态不明。'
    }
    return $proof
}

function Get-CpaLedgerProof($Profile,$s,[string]$Version,[bool]$Loaded,$view,[long]$At) {
    $cfg=$s.config
    $market=if ($null -eq $cfg.market) { 'openai' } else { $cfg.market }
    $capital=if ($null -eq $cfg.PSObject.Properties['capital_multiplier']) { 1 } else { $cfg.capital_multiplier }
    Assert-CpaCheck ($s.schema -eq 1 -and $cfg.mode -ceq 'live' -and $market -ceq $Profile.market -and
        (Test-CpaInteger $capital) -and $capital -eq $Profile.capital_multiplier -and $s.positions -is [array] -and $s.positions.Count -eq 2 -and
        $s.lots -is [array] -and $null -ne $s.PSObject.Properties['pending'] -and
        $s.direction -cin @('lighter_long','lighter_short') -and (Test-CpaInteger $s.sequence) -and
        ![string]::IsNullOrWhiteSpace($s.instance_id)) '旧账本资料不完整。'
    Assert-CpaCheck ($s.paused -is [bool] -and $s.paused -and $s.stop_requested -is [bool] -and $s.stop_requested -and
        $s.resume_after_recovery -is [bool] -and !$s.resume_after_recovery) '请点击“停止交易”，等状态刷新后重新检查。'
    Assert-CpaCheck ($null -eq $s.loss_stop -and $null -eq $s.live_orphan -and $null -eq $s.liquidation_protection -and
        $s.close_requested -is [bool] -and !$s.close_requested -and $s.stop_after_close -is [bool] -and !$s.stop_after_close) '尚有风控或平仓任务。'
    $em=$s.emergency_exit
    if ($null -ne $em) {
        Assert-CpaCheck ((Test-CpaInteger $em.completed_ms) -and $em.completed_ms -gt 0 -and
            (Test-CpaInteger $em.flat_confirmed_ms) -and $em.flat_confirmed_ms -gt 0 -and
            $em.accounting_error -ceq '' -and $em.remaining_units.Count -eq 2 -and
            $em.remaining_units[0] -eq 0 -and $em.remaining_units[1] -eq 0) '紧急平仓尚未完整结束。'
    }
    $step=if ($market -eq 'openai') { 10 } else { 100 }
    $sign=if ($s.direction -ceq 'lighter_long') { 1 } else { -1 }
    $lots=@{}; $total=0L
    foreach ($lot in $s.lots) {
        Assert-CpaCheck (![string]::IsNullOrWhiteSpace($lot.id) -and !$lots.ContainsKey($lot.id) -and
            (Test-CpaInteger $lot.units) -and $lot.units -gt 0 -and $lot.units % $step -eq 0) '持仓组数量异常。'
        $lots[$lot.id]=$lot; $total+=$lot.units
    }
    $parallel=($Version -ceq '0.2.0-rc.58' -and $Loaded -and $null -ne $s.pending)
    $partial=0L
    $times=@()
    foreach ($i in 0,1) {
        Assert-CpaCheck (Test-CpaInteger $s.positions[$i].units) '持仓数据缺失。'
        if ($null -eq $view) { continue }
        $venue=@('lighter','entropy')[$i]
        $alias=$cfg.("${venue}_account")
        $a=$view.accounts[$i]
        Assert-CpaCheck ($view.accounts -is [array] -and $view.accounts.Count -eq 2 -and
            $a.venue -ceq $venue -and ![string]::IsNullOrWhiteSpace($alias) -and $a.account -ceq $alias -and
            $a.authenticated -is [bool] -and $a.authenticated -and (Test-CpaInteger $a.open_orders) -and $a.open_orders -eq 0 -and
            (Test-CpaInteger $a.position_units)) '平台未认证、存在挂单或实际持仓缺失。'
        if ($parallel -and $i -eq 0) {
            $partial=$sign*($s.positions[0].units-$a.position_units)
            Assert-CpaCheck ($partial -gt 0 -and $partial -lt $s.pending.requested_units) 'Lighter 持仓变化与原平仓委托不符。'
        } else {
            Assert-CpaCheck ($a.position_units -eq $s.positions[$i].units) '实际持仓与原账本不一致。'
        }
        Assert-CpaCheck ((Test-CpaInteger $cfg.account_max_age_ms) -and $cfg.account_max_age_ms -gt 0 -and $cfg.account_max_age_ms -le 3000 -and
            (Test-CpaInteger $a.observed_ms) -and $a.observed_ms -le $At -and ($At-$a.observed_ms) -le $cfg.account_max_age_ms) '平台持仓核对已过期，请检查网络后重试。'
        $times+=$a.observed_ms
    }
    if (!$Loaded) {
        Assert-CpaCheck ($null -eq $s.pending -and $total -eq 0) '未加载账户账本仍有持仓或未完成操作，需先核对。'
    }
    $retiring=(Test-CpaSingleUpgrade $Version) -and $Profile.id -cin @('openai','anth')
    if ($retiring) {
        # A matched hedge is still a real position. Do not archive its controls.
        Assert-CpaCheck ($total -eq 0 -and $s.positions[0].units -eq 0 -and $s.positions[1].units -eq 0 -and
            $null -eq $s.pending -and !$s.deferred_rules_recovery) '准备下线的旧账号1仍有持仓或未完成操作。请保留旧后台，核对处理后再检查。'
    }
    $singleHost=Test-CpaSingleHost $Version
    if ($singleHost) {
        Assert-CpaCheck ($s.deferred_rules_recovery -is [bool] -and !$s.deferred_rules_recovery) '旧订单接续状态未确认，请保留旧后台。'
    }
    if ($null -ne $em -and ($retiring -or $singleHost)) {
        Assert-CpaCheck ($em.prior -is [array] -and $em.orders -is [array]) '紧急平仓记录不完整。'
        foreach ($order in ($em.prior + $em.orders)) {
            Assert-CpaCheck ($order.terminal -is [bool] -and $order.terminal) '仍有未完成的紧急平仓单。'
        }
    }
    $tail=$null -ne $s.pending
    if ($parallel) {
        $op=Test-CpaParallelTail $s $lots $total $sign
        foreach ($time in $times) {
            Assert-CpaCheck ($time -gt $s.pending.first.signed_expires_ms) '需先获得旧单签名到期后的两平台最新持仓。'
        }
    } elseif ($tail) {
        Assert-CpaCheck (!$singleHost) "$Version 仍有未完成的订单，请保留旧后台，待订单核对结束并停止后重新检查。"
        Assert-CpaCheck ($Version -cne '0.2.0-rc.43') 'rc43 仍有未完成的订单，请保留旧后台，待订单核对结束并停止后重新检查。'
        Assert-CpaCheck ($Version -cne '0.2.0-rc.42') 'rc42 仍有未完成的订单，请保留旧后台，待订单核对结束并停止后重新检查。'
        Assert-CpaCheck ($Version -cne '0.2.0-rc.41') 'rc41 仍有未完成的订单，请保留旧后台，待订单核对结束并停止后重新检查。'
        Assert-CpaCheck ($Version -cne '0.2.0-rc.40') 'rc40 仍有未完成的订单，请保留旧后台，待订单核对结束并停止后重新检查。'
        Assert-CpaCheck ($Version -cne '0.2.0-rc.39') 'rc39 仍有未完成的订单，请保留旧后台，待订单核对结束并停止后重新检查。'
        $op=Test-CpaTail $s $lots $total $step $sign
        if ($Version -ceq '0.2.0-rc.38') {
            Assert-CpaCheck ($s.deferred_rules_recovery -is [bool] -and $s.deferred_rules_recovery) '这笔订单不属于旧版已确认的最低金额拒单接续。'
        }
    } else {
        Assert-CpaCheck ($s.status -ceq 'stopped' -and $s.positions[0].units -eq $sign*$total -and
            $s.positions[1].units -eq -$sign*$total) '未完全停止或双腿与分组数量不符。'
        $op=''
    }
    # HTTP sorts object keys; the SQLite serializer preserves Rust field order.
    # Compare a common projection, excluding chart samples and funding refreshes.
    # The rc58 lookup time and retry deadline move on every read-only poll.
    # Pin the operation, actual orders, allocations, fills and attempt state.
    $retry=if (!$parallel) { $s.pending.repair_retry_after_ms }
    $key=@($Profile.market,$capital,$cfg.lighter_account,$cfg.entropy_account,$cfg.lighter_address,
        $cfg.entropy_address,$cfg.lighter_account_index,$s.instance_id,$s.sequence,$sign,$total,
        $s.positions[0].units,$s.positions[1].units,$s.emergency_exit.id,$s.emergency_exit.completed_ms,
        $s.deferred_rules_recovery,$op,$s.pending.close_lot_id,$retry,
        $s.pending.recovery_wait_reason,$s.pending.recovery_slippage_bps)
    if ($parallel) {
        $key+=@($s.pending.requested_units,$s.pending.created_ms,$s.pending.level,$s.pending.profit_slippage_bps,
            $s.pending.hedge_value,$s.pending.first.arrival_mid,$s.pending.hedge.arrival_mid)
    }
    foreach ($lot in $s.lots) { $key+=@($lot.id,$lot.level,$lot.units) }
    if ($tail) {
        foreach ($request in $s.pending.first,$s.pending.hedge,$s.pending.repair) {
            $key+=@($request.id,$request.created_ms,$request.expires_ms,$request.signed_expires_ms,$request.limit)
        }
    }
    $key+=@($s.fills.PSObject.Properties.Name | Sort-Object)
    $digest=[Security.Cryptography.SHA256]::Create()
    try { $stamp=[BitConverter]::ToString($digest.ComputeHash([Text.Encoding]::UTF8.GetBytes(($key | ConvertTo-Json -Compress)))) }
    finally { $digest.Dispose() }
    return [pscustomobject]@{Key=$stamp;Tail=$tail;Loaded=$Loaded;Times=$times;Partial=$partial}
}

function Assert-CpaSameWorker($Worker) {
    $end=Get-CpaListener
    Assert-CpaCheck ($Worker.Pid -eq $end.Pid -and $Worker.Started -eq $end.Started -and
        $Worker.Path -ceq $end.Path) '旧进程身份已改变。'
}

function Read-CpaCatalog([string]$Root) {
    $file=Join-Path $Root 'profiles\accounts.json'
    if (!(Test-Path -LiteralPath $file -PathType Leaf)) { return $null }
    Assert-CpaCheck ((Get-Item -LiteralPath $file).Length -le 131072) '账户目录文件超出限制。'
    return ([IO.File]::ReadAllText($file,[Text.Encoding]::UTF8) | ConvertFrom-Json)
}

function Assert-CpaSingleSource([string]$Root,$Health,$Saved=(Read-CpaCatalog $Root)) {
    # The copied on-disk catalog must select exactly the same non-legacy ID as
    # the running server. Labels, positions, or catalog order alone never select it.
    $bad='无法确认原 OPENAI 账号2。请检查旧目录里是否有原始三账户清单及唯一的 50U OPENAI 追加账户。'
    Assert-CpaCheck ($saved.schema -eq 1 -and $saved.profiles -is [array] -and $saved.profiles.Count -eq 3) $bad
    if (Test-CpaSingleHost $Health.version) {
        # Only the retained account is exposed. Both retired IDs remain on disk.
        Assert-CpaCheck ($Health.single_openai -is [bool] -and $Health.single_openai -and
            $null -eq $Health.migration_warning -and $Health.profiles.Count -eq 1) '请确认旧程序只显示已接管的 OPENAI 账户，并且没有账户迁移告警。'
        foreach ($id in 'openai','anth') {
            $old=@($saved.profiles | Where-Object { $_.id -ceq $id -and $_.market -ceq $id })
            Assert-CpaCheck ($old.Count -eq 1 -and ($null -eq $old[0].PSObject.Properties['capital_multiplier'] -or
                ((Test-CpaInteger $old[0].capital_multiplier) -and $old[0].capital_multiplier -eq 1))) $bad
        }
    } else {
        Assert-CpaCheck ($Health.profiles.Count -eq 3) $bad
    }
    $target=@($Health.profiles | Where-Object {
        $_.id -cmatch '^p-[a-f0-9]{32}\z' -and $_.market -ceq 'openai' -and $_.capital_multiplier -eq 10
    })
    Assert-CpaCheck ($target.Count -eq 1) $bad
    foreach ($p in $Health.profiles) {
        $m=@($saved.profiles | Where-Object { $_.id -ceq $p.id })
        Assert-CpaCheck ($m.Count -eq 1 -and $m[0].market -ceq $p.market) $bad
        $tier=if ($null -eq $m[0].PSObject.Properties['capital_multiplier']) { 1 } else { $m[0].capital_multiplier }
        Assert-CpaCheck ((Test-CpaInteger $tier) -and $tier -eq $p.capital_multiplier) $bad
    }
}

function Confirm-CpaSuspendedHandoff($Worker,$Health,[string]$Root,$Prior) {
    $script:CpaPhase='挂起复核'
    $script:CpaBlocker='未能确认旧后台已保持挂起。'
    Write-Host '旧后台仍在处理旧单。请在 90 秒内仅挂起下列旧后台，勿结束进程。'
    Write-Host "PID $($Worker.Pid)   $($Worker.Path)"
    Write-Host '资源监视器 → CPU → 右键对应 PID → 挂起进程。保留本窗口，等候复核。'
    $watch=[Diagnostics.Stopwatch]::StartNew()
    $suspended=$false
    for ($poll=0; $poll -lt 180 -and $watch.ElapsedMilliseconds -lt 90000; $poll++) {
        if (Test-CpaSuspended $Worker) { $suspended=$true; break }
        Start-Sleep -Milliseconds 500
    }
    Assert-CpaCheck $suspended '未在时限内确认旧后台全部线程已挂起。'
    Assert-CpaSameWorker $Worker
    $script:CpaBlocker='挂起前后账户清单发生变化或无法读取。'
    $catalog=Read-CpaCatalog $Root
    if (Test-CpaSingleHost $Health.version) {
        Assert-CpaSingleSource $Root $Health $catalog
    } elseif ($null -eq $catalog) {
        # Older installations without a catalog contain only the two built-in profiles.
        Assert-CpaCheck ($Health.profiles.Count -eq 2) $script:CpaBlocker
    } else {
        Assert-CpaCheck ($catalog.schema -eq 1 -and $catalog.profiles -is [array] -and
            $catalog.profiles.Count -eq $Health.profiles.Count) $script:CpaBlocker
        for ($i=0; $i -lt $catalog.profiles.Count; $i++) {
            $saved=$catalog.profiles[$i]; $live=$Health.profiles[$i]
            $tier=if ($null -eq $saved.PSObject.Properties['capital_multiplier']) { 1 } else { $saved.capital_multiplier }
            Assert-CpaCheck ($saved.id -ceq $live.id -and $saved.market -ceq $live.market -and
                $tier -eq $live.capital_multiplier) $script:CpaBlocker
        }
    }
    foreach ($profile in $Health.profiles) {
        $script:CpaPhase="挂起复核 $($profile.market.ToUpperInvariant())"
        $old=$Prior[$profile.id]
        if ($old.Loaded) {
            $state=Read-CpaSuspendedState $Root $profile.id
        } else {
            $state=Read-CpaDormantState $Root $profile.id ($old.Key -cne 'unused')
            if ($null -eq $state -and $old.Key -ceq 'unused') { continue }
        }
        $proof=Get-CpaLedgerProof $profile $state $Health.version $old.Loaded $null 0
        Assert-CpaCheck ($proof.Key -ceq $old.Key -and $proof.Tail -eq $old.Tail) '挂起时账本与联网检查不一致，请核对是否已有新订单或成交。'
    }
    Assert-CpaSameWorker $Worker
    Assert-CpaCheck (Test-CpaSuspended $Worker) '复核期间旧进程恢复了运行。'
    $script:CpaPhase=''
}

function Invoke-CpaUpgradeCheck {
    $script:CpaBlocker='无法核实旧后台、账户或账本，请保持旧程序运行并重新检查。'
    $script:CpaPhase=''
    $prior=@{}
    $changed='两次检查期间后台、账户或持仓发生变化，请重新检查。'
    foreach ($scan in 1,2) {
        if ($scan -eq 2) { Start-Sleep -Milliseconds 3100 }
        $worker=Get-CpaListener
        $health=Read-CpaLocal '/health'
        Assert-CpaCheck ($health.application -ceq 'openai-paired-trader' -and
            $health.version -cin @('0.2.0-rc.36','0.2.0-rc.37','0.2.0-rc.38','0.2.0-rc.39','0.2.0-rc.40','0.2.0-rc.41','0.2.0-rc.42','0.2.0-rc.43','0.2.0-rc.44','0.2.0-rc.45','0.2.0-rc.46','0.2.0-rc.47','0.2.0-rc.48','0.2.0-rc.49','0.2.0-rc.50','0.2.0-rc.51','0.2.0-rc.52','0.2.0-rc.53','0.2.0-rc.54','0.2.0-rc.55','0.2.0-rc.56','0.2.0-rc.57','0.2.0-rc.58','0.2.0-rc.59','0.2.0-rc.60','0.2.0-rc.61','0.2.0-rc.62','0.2.0-rc.63') -and $health.build.version -ceq $health.version -and
            $health.build.runtime -ceq 'live' -and $health.build.dirty -is [bool] -and !$health.build.dirty) '请检查旧版号，本工具只核对 rc36 至 rc63 的正式 Windows 实盘包。'
        $singleHost=Test-CpaSingleHost $health.version
        if ($health.version -ceq '0.2.0-rc.63') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq 'b157f997c29b6242233d161c12c1d1a5ee2ed198' -and
                $health.build.strategy_core_sha256 -is [string] -and
                $health.build.strategy_core_sha256 -ceq '155c71edb3fa01ea0e23ae519bb11f9a0511126f7765e982ebc6b781049fd85d' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc63 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.62') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq 'babd6412a6591d4dd4a594e8ec4abc92602f79c9' -and
                $health.build.strategy_core_sha256 -is [string] -and
                $health.build.strategy_core_sha256 -ceq 'a9fc92a75a3b313cba378546db879b09c939ef5fce100dd2f710d0bd699a2719' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc62 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.61') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq '458f31e8037d6e7698c6a20c6a0d1abbd9795436' -and
                $health.build.strategy_core_sha256 -is [string] -and
                $health.build.strategy_core_sha256 -ceq '00abe191ec7d7e30b97cba0378c9aaa1fb17078f7a6ac1c7f91236b674825d30' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc61 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.60') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq '19c4ea74aaed8fa45a6f3bd0e087738d44201d13' -and
                $health.build.strategy_core_sha256 -is [string] -and
                $health.build.strategy_core_sha256 -ceq '4e489302cd9ba866a82912b236d5e890af03dd2e3313f55da13dc20218cda9d2' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc60 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.59') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq 'ea957b64ab310a334cdc50f8c99bd20955fd4f5f' -and
                $health.build.strategy_core_sha256 -is [string] -and
                $health.build.strategy_core_sha256 -ceq 'cc3fe4e13fbe977e3a3cd0f34274e33c38eb5ebdcfc1a71629028a853c3941d6' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc59 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.58') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq '1451a2bf2b5acb80d9c82a80426012be35663886' -and
                $health.build.strategy_core_sha256 -is [string] -and
                $health.build.strategy_core_sha256 -ceq 'a842643f0d1e317a623f9c8daef69e3d16f55baf4fff799364afef859661f433' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc58 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.57') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq '06985d9a2ad18d18709af029d08ec3dacefc77b7' -and
                $health.build.strategy_core_sha256 -is [string] -and
                $health.build.strategy_core_sha256 -ceq 'a0bbb4b4e1e39b2aa64f615cde3393719b95585a9a183ff507425cc5eae99a2a' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc57 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.56') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq 'b758335245045ebc09e758fe3dfddf44adfa5378' -and
                $health.build.strategy_core_sha256 -is [string] -and
                $health.build.strategy_core_sha256 -ceq 'a4cb1226388b2cf61e7e2f510e5319b0dda9ea313de64c17cfb41215fa477e08' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc56 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.55') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq '5c25c42b107f6a79fd2c6dce99bc14bc80515f2a' -and
                $health.build.strategy_core_sha256 -is [string] -and
                $health.build.strategy_core_sha256 -ceq 'b0f212195fe9bd952f3226d858117200446eb5c1cfcb7f52a64bc928c66104a5' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc55 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.54') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq '0dfc30c78d0aa3ee93fd41e756bcfdf2c7bbb5dd' -and
                $health.build.strategy_core_sha256 -is [string] -and
                $health.build.strategy_core_sha256 -ceq 'aa1d9947fee8764f778b7bce8c64b128a60a918d47f84f694a5178b7e9e585de' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc54 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.53') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq '71f963138b7088bed2323d8044679a439b01c0e8' -and
                $health.build.strategy_core_sha256 -is [string] -and
                $health.build.strategy_core_sha256 -ceq '52263ea3dde02b04b338a372b7dd7bd0cd34a4e8df2cb17e964fd01004ad7085' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc53 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.52') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq '7aa9d61c6e024accaecac0d939c514525af0942e' -and
                $health.build.strategy_core_sha256 -is [string] -and
                $health.build.strategy_core_sha256 -ceq '6e9aebbe0c08101e4525a1bf12c80ef96a0cdd7af9d18330d22964fd7b81aa2e' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc52 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.51') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq 'fd2f156f8fb4f3ec30a5130c2070255bbf0b3fbc' -and
                $health.build.strategy_core_sha256 -is [string] -and
                $health.build.strategy_core_sha256 -ceq 'eef5cff04a9ad030cca707bf961616203e3c39990a14fa689e36b4d712f0b750' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc51 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.50') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq '792da2aad1bf34bda8f0e4d592a262fe18e9a03c' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc50 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.49') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq '92ab8a67f0bc7a95049897a42f239aec63d8a76e' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc49 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.48') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq 'a1737c166519b454cf3614e933c83761e4881c4d' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc48 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.47') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq '3297dd390f695e1fc5656ccd5dd2bb504d2aa897' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc47 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.46') {
            Assert-CpaCheck ($health.build.source_commit -is [string] -and
                $health.build.source_commit -ceq 'bc9b3c32f7beaae38daa5dcdb8a400fe0a0ade9f' -and
                $health.build.target -is [string] -and $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc46 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.45') {
            Assert-CpaCheck ($health.build.source_commit -ceq 'd3c49dc7770ef2bcb677bbcb0976539752ee0fcb' -and
                $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc45 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.44') {
            Assert-CpaCheck ($health.build.source_commit -ceq '10d063e6c07b7d2975f681fd6fb65cdf7e032c60' -and
                $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc44 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.43') {
            Assert-CpaCheck ($health.build.source_commit -ceq '0885f1640b2c031ea8d91c6e1f68c2eefa9f4381' -and
                $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc43 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.42') {
            Assert-CpaCheck ($health.build.source_commit -ceq '89bccf9c856269311f8992738548bf29d4328e91' -and
                $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc42 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.41') {
            Assert-CpaCheck ($health.build.source_commit -ceq 'a95e61339df3a8665f82568f325cd4122e1a9da4' -and
                $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc41 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.40') {
            Assert-CpaCheck ($health.build.source_commit -ceq '8929b630e7763ad4186401fec260a2785dd43aa2' -and
                $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc40 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.39') {
            Assert-CpaCheck ($health.build.source_commit -ceq 'a1351b4b104c0c7f58759150f13b1c40f7fc7df9' -and
                $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc39 原版 Windows 构建。'
        }
        if ($health.version -ceq '0.2.0-rc.38') {
            Assert-CpaCheck ($health.build.source_commit -ceq '594e693baa4f5dace671c20dbabb49f62b6856e9' -and
                $health.build.target -ceq 'x86_64-pc-windows-msvc') '无法验证 rc38 原版 Windows 构建。'
        }
        $root=Get-CpaRoot $health.data_dir
        $expected=Get-CpaRoot ([IO.Path]::Combine([IO.Path]::GetDirectoryName($worker.Path),'data'))
        Assert-CpaCheck ($root -ieq $expected) '旧程序与 data 目录不一致。'
        $identity="$($worker.Pid)|$($worker.Started)|$($worker.Path)|$root|$($health.version)"
        if ($scan -eq 1) { $original=$identity } else { Assert-CpaCheck ($original -ceq $identity) $changed }
        $bad='无法确认全部账户清单。'
        Assert-CpaCheck ($health.profiles -is [array] -and ($singleHost -or $health.profiles.Count -ge 2) -and $health.profiles.Count -le 32) $bad
        if (Test-CpaSingleUpgrade $health.version) { Assert-CpaSingleSource $root $health }
        $seen=@{}; $loaded=0; $tails=0
        foreach ($item in $health.profiles) {
            $id=$item.id
            Assert-CpaCheck ($id -is [string] -and $id -cmatch '^(openai|anth|p-[a-f0-9]{32})\z' -and !$seen.ContainsKey($id) -and
                $item.market -cin @('openai','anth') -and $item.mode -ceq 'live' -and
                (Test-CpaInteger $item.capital_multiplier) -and $item.capital_multiplier -in 1,10) $bad
            $seen[$id]=$true
            $script:CpaPhase="第 $($seen.Count) 个账户 $($item.market.ToUpperInvariant())"
            if ($id -cin @('openai','anth')) {
                Assert-CpaCheck ($item.market -ceq $id -and $item.capital_multiplier -eq 1) $bad
                $route="/api/$id-inventory"
            } else { $route="/api/accounts/$id/inventory" }
            $reply=Read-CpaLocal $route
            $proof=Get-CpaEvidence $item $reply $root $health.version ([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds())
            if ($proof.Loaded) { $loaded++ }
            if ($proof.Tail) { $tails++ }
            if ($scan -eq 1) {
                if ($proof.Partial -gt 0) { Confirm-CpaFinalFill $reply.data.view.snapshot.pending $proof.Partial }
                $prior[$id]=$proof
            } else {
                $old=$prior[$id]
                Assert-CpaCheck ($null -ne $old -and $old.Key -ceq $proof.Key -and $old.Loaded -eq $proof.Loaded -and
                    $old.Partial -eq $proof.Partial) $changed
                if ($proof.Loaded) {
                    Assert-CpaCheck ($old.Times[0] -lt $proof.Times[0] -and $old.Times[1] -lt $proof.Times[1]) '两平台的账户数据未全部更新，请检查网络后重试。'
                }
            }
            $script:CpaPhase=''
        }
        Assert-CpaCheck (($singleHost -or ($seen.ContainsKey('openai') -and $seen.ContainsKey('anth'))) -and $seen.Count -eq $prior.Count) $bad
        Assert-CpaCheck ($loaded -gt 0 -and $tails -le 1) '没有已加载账户或有多个待处理账户，不能确认交接。'
    }
    Assert-CpaSameWorker $worker
    $frozen=$tails -eq 1 -and $health.version -cin @('0.2.0-rc.38','0.2.0-rc.58')
    if ($frozen) { Confirm-CpaSuspendedHandoff $worker $health $root $prior }
    return [pscustomobject]@{TailCount=$tails; Loaded=$loaded; Count=$seen.Count; Pid=$worker.Pid; Path=$worker.Path; Version=$health.version;Suspended=$frozen}
}

if ($MyInvocation.InvocationName -ne '.') {
    try {
        Write-Host '正在只读核对旧后台和全部账户，请勿操作交易或切换账户。'
        $result=Invoke-CpaUpgradeCheck
        Write-Host "旧后台 $($result.Version)   PID $($result.Pid)   共 $($result.Count) 个账户，已加载 $($result.Loaded) 个"
        Write-Host $result.Path
        if ($result.Suspended) {
            Write-Host '挂起复核通过。旧后台仍有一笔单边差额尚未配平，请保持挂起，按升级说明交接。'
        } elseif ($result.TailCount -eq 1) {
            Write-Host '检查通过。仍有一笔单边差额尚未配平，仅可按升级说明接续原平仓。'
        } else {
            if ((Test-CpaSingleUpgrade $result.Version) -and $result.Loaded -lt $result.Count) {
                Write-Host '未加载的旧账户仅核对了本地账本。请先到两平台确认这些账户均已空仓且无挂单，不一致时不要退出或升级。'
            }
            Write-Host '检查通过。没有待接续的订单，确认上述条件后请在旧程序中正常退出所有账户。'
        }
        Write-Host '检查未关闭后台，未下单，未改账。状态改变后请重新检查。'
        exit 0
    } catch {
        Write-Host "检查未通过。$script:CpaPhase $script:CpaBlocker"
        if ($script:CpaPhase -like '挂起复核*') {
            Write-Host '若已挂起，请在资源监视器对同一旧进程点“恢复进程”，重新核对旧版诊断。'
        }
        Write-Host '请勿强制结束进程或复制运行中的 data。'
        exit 1
    }
}
