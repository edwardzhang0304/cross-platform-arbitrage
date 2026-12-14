# Read-only Windows handoff check. Never call a trading/control endpoint or write to data.
[CmdletBinding()]
param([ValidateRange(1024,65535)][int]$Port=18794)
$ErrorActionPreference='Stop'

function Assert-CpaCheck([bool]$Valid,[string]$Message) {
    if (!$Valid) { $script:CpaBlocker=$Message; throw 'Upgrade check failed' }
}
function Test-CpaInteger($Value) { return ($Value -is [int] -or $Value -is [long]) }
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

function Read-CpaDormantState([string]$Root,[string]$Id,[bool]$Configured) {
    $relative=if ($Id -eq 'openai') { 'runtime\openai-inventory\live.sqlite' } else { "profiles\$Id-live\runtime\inventory.sqlite" }
    $path=Join-Path $Root $relative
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

function Get-CpaEvidence($Profile,$Reply,[string]$Root,[string]$Version,[long]$At) {
    $d=$Reply.data; $view=$d.view
    Assert-CpaCheck ($Reply.ok -is [bool] -and $Reply.ok -and $d.live_build -is [bool] -and $d.live_build -and
        $d.profile.id -ceq $Profile.id -and $d.profile.market -ceq $Profile.market -and
        $d.profile.capital_multiplier -eq $Profile.capital_multiplier -and $d.build.version -ceq $Version -and
        $d.build.runtime -ceq 'live' -and (Get-CpaRoot $d.data_dir) -ieq $Root -and
        $d.configured -is [bool] -and $null -ne $d.PSObject.Properties['view']) '账户和旧后台身份或数据目录不匹配。'
    if ($null -ne $view) {
        Assert-CpaCheck ($d.configured -and $null -eq $d.startup_failure -and $view.submission_enabled -is [bool] -and !$view.submission_enabled) '请先对每个运行中的账户点击“停止交易”。'
        $s=$view.snapshot
    } else {
        $s=Read-CpaDormantState $Root $Profile.id ($d.configured -or $d.vault_exists -or $null -ne $d.startup_failure)
        if ($null -eq $s -and !$d.configured -and $d.vault_exists -is [bool] -and !$d.vault_exists -and $null -eq $d.startup_failure) { return [pscustomobject]@{Key='unused';Tail=$false;Loaded=$false} }
    }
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
            (Test-CpaInteger $a.position_units) -and $a.position_units -eq $s.positions[$i].units) '平台未认证、存在挂单或实际持仓与原账本不一致。'
        Assert-CpaCheck ((Test-CpaInteger $cfg.account_max_age_ms) -and $cfg.account_max_age_ms -gt 0 -and $cfg.account_max_age_ms -le 3000 -and
            (Test-CpaInteger $a.observed_ms) -and $a.observed_ms -le $At -and ($At-$a.observed_ms) -le $cfg.account_max_age_ms) '平台持仓核对已过期，请检查网络后重试。'
        $times+=$a.observed_ms
    }
    if ($null -eq $view) {
        Assert-CpaCheck ($null -eq $s.pending -and $total -eq 0) '未加载账户账本仍有持仓或未完成操作，需先核对。'
    }
    $tail=$null -ne $s.pending
    if ($tail) {
        $op=Test-CpaTail $s $lots $total $step $sign
    } else {
        Assert-CpaCheck ($s.status -ceq 'stopped' -and $s.positions[0].units -eq $sign*$total -and
            $s.positions[1].units -eq -$sign*$total) '未完全停止或双腿与分组数量不符。'
        $op=''
    }
    return [pscustomobject]@{Key="$($s.instance_id)|$($s.sequence)|$total|$op|$($s.positions[0].units)|$($s.positions[1].units)";Tail=$tail;Loaded=($null -ne $view);Times=$times}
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
            $health.version -cin @('0.2.0-rc.36','0.2.0-rc.37') -and $health.build.version -ceq $health.version -and
            $health.build.runtime -ceq 'live' -and $health.build.dirty -is [bool] -and !$health.build.dirty) '请检查旧版号，本工具只核对 rc36 和 rc37 的正式 Windows 实盘包。'
        $root=Get-CpaRoot $health.data_dir
        $expected=Get-CpaRoot ([IO.Path]::Combine([IO.Path]::GetDirectoryName($worker.Path),'data'))
        Assert-CpaCheck ($root -ieq $expected) '旧程序与 data 目录不一致。'
        $identity="$($worker.Pid)|$($worker.Started)|$($worker.Path)|$root|$($health.version)"
        if ($scan -eq 1) { $original=$identity } else { Assert-CpaCheck ($original -ceq $identity) $changed }
        $bad='无法确认全部账户清单。'
        Assert-CpaCheck ($health.profiles -is [array] -and $health.profiles.Count -ge 2 -and $health.profiles.Count -le 32) $bad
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
            if ($scan -eq 1) { $prior[$id]=$proof } else {
                $old=$prior[$id]
                Assert-CpaCheck ($null -ne $old -and $old.Key -ceq $proof.Key -and $old.Loaded -eq $proof.Loaded) $changed
                if ($proof.Loaded) {
                    Assert-CpaCheck ($old.Times[0] -lt $proof.Times[0] -and $old.Times[1] -lt $proof.Times[1]) '两平台的账户数据未全部更新，请检查网络后重试。'
                }
            }
            $script:CpaPhase=''
        }
        Assert-CpaCheck ($seen.ContainsKey('openai') -and $seen.ContainsKey('anth') -and $seen.Count -eq $prior.Count) $bad
        Assert-CpaCheck ($loaded -gt 0 -and $tails -le 1) '没有已加载账户或有多个待处理账户，不能确认交接。'
    }
    $end=Get-CpaListener
    Assert-CpaCheck ($worker.Pid -eq $end.Pid -and $worker.Started -eq $end.Started -and $worker.Path -ceq $end.Path) $changed
    return [pscustomobject]@{TailCount=$tails; Loaded=$loaded; Count=$seen.Count; Pid=$worker.Pid; Path=$worker.Path; Version=$health.version}
}

if ($MyInvocation.InvocationName -ne '.') {
    try {
        Write-Host '正在只读核对旧后台和全部账户，请勿操作交易或切换账户。'
        $result=Invoke-CpaUpgradeCheck
        Write-Host "旧后台 $($result.Version)   PID $($result.Pid)   共 $($result.Count) 个账户，已加载 $($result.Loaded) 个"
        Write-Host $result.Path
        if ($result.TailCount -eq 1) {
            Write-Host '检查通过。仍有一笔单边差额尚未配平，仅可按升级说明接续原平仓。'
        } else {
            Write-Host '检查通过。没有待接续的订单，请在旧程序中正常退出所有账户。'
        }
        Write-Host '检查未关闭后台，未下单，未改账。状态改变后请重新检查。'
        exit 0
    } catch {
        Write-Host "检查未通过。$script:CpaPhase $script:CpaBlocker"
        Write-Host '请勿强制结束进程或复制运行中的 data。'
        exit 1
    }
}
