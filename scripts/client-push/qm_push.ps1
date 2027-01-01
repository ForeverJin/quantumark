<#
.SYNOPSIS
  把本机目录增量推送到 quantumark 的 SMB 投递目录（Windows）。

.DESCRIPTION
  服务端上传成功后会删掉投递目录里的文件，所以目标目录不能当作“远端状态”做
  robocopy /MIR 之类的镜像。本脚本在本机保存一份“已发送清单”（路径 → 大小 +
  mtime），每次只发送新增/变化的文件，并保证写入是原子的：
      先写 <文件名>.part -> rename 成正式名
  这样服务端任何时刻扫描到的都是完整文件；`.part` 也会被服务端的默认排除规则跳过。
  默认不逐文件强制落盘（Flush），在 SMB 上每个 flush 都是一次同步往返；需要严格
  落盘时加 -Fsync。脚本自身、.DS_Store、._*、*.tmp/*.part 等会直接跳过。

  目标目录是队列，不是存储：服务端上传成功后会删掉文件，不要手工清理。

  只按大小 + mtime 判断变化；脚本会保留源文件的 LastWriteTimeUtc。
  以 .tmp / .part 结尾的源文件会被服务端排除规则跳过，尽量别用这种名字。

  目录结构（默认保留源目录名）：
    -Source D:\photos -Client mypc        ->  <Dest>\mypc\photos\<相对路径>
    -Flat                                 ->  <Dest>\mypc\<相对路径>
    -Subdir 2026\photos                   ->  <Dest>\mypc\2026\photos\<相对路径>
  改了 -Source / -Dest / -Client / -Subdir 会被当成新目标、重新全量发送一次；
  同一客户端可以推多个目录，清单按“目标 + 布局”分别记录。

  第一次想用资源管理器粘贴省时间：先把整棵树粘到 <Dest>\<Client>\<目录名>\，再跑
  一次脚本（首次运行会自动认领，也可以显式加 -Adopt）。大小 + mtime（1 秒容差）
  一致的文件直接记入清单，不会重抄；之后正常增量。

  源端删除的文件会写进共享里的 .qm-delete 标记，服务端下一轮删掉 115 对应文件并清
  索引；只对清单里记过、已经发送过的文件生效，-Full 不产生删除。

.EXAMPLE
  .\qm_push.ps1 -Source D:\photos -Dest \\armbian\quantumark-inbox -Client mypc

.EXAMPLE
  .\qm_push.ps1 -Source D:\photos -Dest Z:\ -Client mypc -DryRun

.EXAMPLE
  .\qm_push.ps1 -Source D:\photos -Dest Z:\ -Client mypc -Subdir 2026\photos

.EXAMPLE
  .\qm_push.ps1 -Source D:\photos -Dest Z:\ -Client mypc -Adopt

.EXAMPLE
  # 共享根与队列分开；可选设备回执与常驻
  .\qm_push.ps1 -Source D:\photos -Dest Z:\ -Queue jin-nas -Client mypc
  .\qm_push.ps1 -Source D:\photos -Dest Z:\ -Queue jin-nas -Client mypc `
    -ReceiptConfig "$HOME\.config\quantumark\mypc.qm-receipt.json"
  .\qm_push.ps1 -Source D:\photos -Dest Z:\ -Queue jin-nas -Client mypc -IntervalSeconds 300

  -ReceiptConfig 指向网页「启用回执」时下载的配置文件，里面是明文设备密钥：
  放在本机私有目录，不要提交 Git、不要放进被备份的源目录。回执不改变退出码语义。

.NOTES
  定时推送（任务计划程序，每天 02:10；SYSTEM 运行时用 ProgramData 存清单）：
    schtasks /Create /TN "quantumark-push" /SC DAILY /ST 02:10 /RU SYSTEM /RL HIGHEST `
      /TR "powershell.exe -NoProfile -ExecutionPolicy Bypass -File C:\tools\qm_push.ps1 -Source D:\photos -Dest \\armbian\quantumark-inbox -Client mypc -StateDir C:\ProgramData\quantumark-push"

  用 UNC 路径时，先让 SYSTEM 能访问共享（例如先 net use 或用计算机账户授权）。
  退出码：0 全部成功；1 有文件失败；2 参数/挂载等致命错误。
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Source,
    [Parameter(Mandatory = $true)][string]$Dest,
    [string]$Client = $env:COMPUTERNAME,
    [string]$Subdir,
    [switch]$Flat,
    [switch]$Adopt,
    [string]$StateDir = (Join-Path $env:LOCALAPPDATA "quantumark-push"),
    [string]$ReceiptConfig,
    [hashtable]$Transfer,
    [hashtable]$Monitor,
    [ValidateRange(0L,9223372036854775807L)][long]$ReserveBytes = 5GB,
    [string]$Queue,
    [string[]]$ExcludeNames = @(),
    [int]$IntervalSeconds = 0,
    [switch]$Full,
    [switch]$DryRun,
    [switch]$Fsync,
    [hashtable]$CapacityBatch = @{ Remaining = 1; Bytes = 0L; Files = 0L }
)

$ErrorActionPreference = "Stop"
$ManifestVersion = 2
$ChunkSize = 4MB
$SaveEvery = 20
$Tombstone = '.qm-delete'

function Write-Log([string]$Message) {
    Write-Host ("{0} {1}" -f (Get-Date -Format "yyyy-MM-dd HH:mm:ss"), $Message)
}

function Stop-Fatal([string]$Message) {
    [Console]::Error.WriteLine(("{0} 错误: {1}" -f (Get-Date -Format "yyyy-MM-dd HH:mm:ss"), $Message))
    exit 2
}

function Get-FilesRecursive([string]$Root) {
    $stack = [System.Collections.Generic.Stack[string]]::new()
    $stack.Push($Root)
    while ($stack.Count -gt 0) {
        $dir = $stack.Pop()
        try {
            $entries = [System.IO.DirectoryInfo]::new($dir).GetFileSystemInfos()
        }
        catch {
            Stop-Fatal ("扫描目录 {0} 失败，本轮停止，不同步删除: {1}" -f $dir, $_.Exception.Message)
        }
        foreach ($entry in $entries) {
            try {
                if ($entry.Name -in $ExcludeNames) { continue }
                # 不跟随符号链接 / junction，避免把别的目录卷进来
                if (($entry.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
                    if ($entry -is [System.IO.FileInfo]) {
                        Write-Log ("警告: 跳过重解析点文件 {0}" -f $entry.FullName)
                    }
                    continue
                }
                if ($entry -is [System.IO.DirectoryInfo]) {
                    if ($entry.Name -notin @('@eaDir', '#recycle', '.stfolder')) {
                        $stack.Push($entry.FullName)
                    }
                }
                elseif ($entry -is [System.IO.FileInfo]) {
                    $entry
                }
            }
            catch {
                Stop-Fatal ("扫描 {0} 失败，本轮停止，不同步删除: {1}" -f $entry.FullName, $_.Exception.Message)
            }
        }
    }
}

function Read-Receipts {
    $path = [System.IO.Path]::GetFullPath($ReceiptConfig)
    foreach ($root in @($srcFull, $shareRoot)) {
        if ($path.StartsWith($root + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
            Stop-Fatal "回执配置必须放在源目录和共享目录之外"
        }
    }
    try {
        $cfg = [System.IO.File]::ReadAllText($path) | ConvertFrom-Json
        if (-not $destFull.Replace('\', '/').EndsWith("/" + $cfg.queue, [StringComparison]::Ordinal)) {
            Stop-Fatal "回执配置与投递队列不一致"
        }
        $url = [Uri]$cfg.url
        if ($cfg.device -cne $Client -or $cfg.token -cnotmatch '^[a-f0-9]{64}$' -or
            $url.UserInfo -or $url.Query -or $url.Fragment -or
            $url.AbsolutePath -cnotmatch '^/api/inbound/[0-9]+/receipts$' -or
            ($url.Scheme -ne 'https' -and -not ($url.Scheme -eq 'http' -and
                ($url.IsLoopback -or $cfg.allow_http -eq $true)))) {
            Stop-Fatal "回执配置无效、设备名不一致或未允许内网 HTTP"
        }
    }
    catch { Stop-Fatal "无法读取回执配置，请重新下载" }
    $keys = @($files.Keys)
    $prefix = if ($Subdir) { "$Subdir/" } else { "" }
    try {
        for ($start = 0; $start -lt $keys.Count; $start += 256) {
            $end = [Math]::Min($start + 256, $keys.Count)
            $rows = @(for ($i = $start; $i -lt $end; $i++) {
                $key = $keys[$i]
                $item = $files[$key]
                $ticks = if ($item.queueTicks) { $item.queueTicks } else { $item.mtime }
                @{ rel = "$prefix$key"; size = $item.size; mtime_ns = ([int64]$ticks - 621355968000000000L) * 100L }
            })
            $json = @{ device = $Client; files = $rows } | ConvertTo-Json -Depth 5 -Compress
            $headers = @{ Authorization = "Bearer " + $cfg.token }
            $res = Invoke-RestMethod -Method Post -Uri $url -Headers $headers -TimeoutSec 15 -MaximumRedirection 0 -ContentType 'application/json' -Body ([Text.Encoding]::UTF8.GetBytes($json))
            if ($res.states.Count -ne $rows.Count) { throw "回执数量不符" }
            for ($i = $start; $i -lt $end; $i++) {
                $status = $res.states[$i - $start]
                if ($status -cnotin @('confirmed', 'pending', 'retrying', 'quarantined')) { throw "回执状态错误" }
                $files[$keys[$i]].receipt = $status
            }
        }
        return $true
    }
    catch {
        Write-Log "回执查询失败，请检查网络和设备授权。本轮继续投递新文件，不据此补发"
        return $false
    }
}

function Save-Manifest {
    $obj = [ordered]@{ version = $ManifestVersion; layouts = $layouts }
    $json = $obj | ConvertTo-Json -Depth 6 -Compress
    $tmp = "$ManifestPath.tmp"
    [System.IO.File]::WriteAllText($tmp, $json, [System.Text.UTF8Encoding]::new($false))
    Move-Item -LiteralPath $tmp -Destination $ManifestPath -Force
}

# UNC 共享按当前用户的配额计算可用空间。检测失败时保留断点。
function Get-ShareFreeBytes([string]$Path) {
    if (-not ('Quantumark.Space' -as [type])) {
        Add-Type -Namespace Quantumark -Name Space -MemberDefinition '
            [System.Runtime.InteropServices.DllImport("kernel32.dll", CharSet=System.Runtime.InteropServices.CharSet.Unicode, SetLastError=true)]
            public static extern bool GetDiskFreeSpaceEx(string path, out ulong free, out ulong total, out ulong available);'
    }
    [uint64]$free = 0
    [uint64]$disk = 0
    [uint64]$available = 0
    if (-not [Quantumark.Space]::GetDiskFreeSpaceEx(($Path.TrimEnd('\') + '\'), [ref]$free, [ref]$disk, [ref]$available)) {
        throw '无法读取 SMB 共享剩余空间'
    }
    return $free
}

function Send-FileProgress([string]$Phase, [long]$Done, [long]$Speed = 0) {
    $progress = @{ name = $file.Name; size = $size; done = $Done; speed = $Speed; phase = $Phase }
    if ($Monitor) {
        $progress.id = $Monitor.Id
        if ($Transfer -and $rel -cmatch '^[^/]+/[0-9]{4}-[0-9]{2}-[0-9]{2}/([a-f0-9]{32})/[^/]+$') {
            $artifact = $Matches[1]
            $ticket = Join-Path $Monitor.Dir "$artifact.pending"
            if ([IO.File]::Exists($ticket) -and [IO.File]::ReadAllText($ticket) -ceq $Monitor.Id) {
                $record = $progress.Clone()
                $record.id = $artifact
                $record.folder = $Monitor.Id
                $record.batch = $fileBatch
                $record.rel = $rel
                $record.updated = [DateTime]::UtcNow.ToString('o')
                $record.cloud_path = "$($Monitor.Remote)/$Client/转存-$($Monitor.Id)/$fileBatch/$Subdir/$rel"
                $record.verified = $Phase -eq 'confirmed'
                $statusFile = Join-Path $Monitor.Dir "$artifact.json"
                try {
                    [IO.File]::WriteAllText("$statusFile.tmp", ($record | ConvertTo-Json -Compress))
                    Move-Item -LiteralPath "$statusFile.tmp" -Destination $statusFile -Force
                    if ($record.verified) { [IO.File]::Delete($ticket) }
                } catch { Write-Warning '无法更新本机单文件进度' }
            }
        }
        # 小文件只记本机状态，避免逐文件请求拖慢批量投递。
        if ($size -ge 64MB) {
            try {
                $httpProgress = $Monitor.Request.Clone()
                $httpProgress.TimeoutSec = 3
                $msg = @{ progress = $progress; revision = $Monitor.Revision
                    transfers = $Monitor.Allowed; urgent = $Monitor.Urgent } | ConvertTo-Json -Depth 5 -Compress
                $null = Invoke-RestMethod @httpProgress -Body ([Text.Encoding]::UTF8.GetBytes($msg))
            } catch { Write-Verbose '进度上报失败，继续复制' }
        }
    }
    if ($Phase -eq 'copying' -and $size -ge 64MB) {
        Write-Progress -Activity '投递到 NAS' -Status ("{0}  {1:N1} MB/s" -f $file.Name, ($Speed / 1MB)) -PercentComplete (100.0 * $Done / [Math]::Max(1L,$size))
    }
}

function Assert-ShareSpace([long]$Remaining) {
    if ((Get-ShareFreeBytes $shareRoot) -lt ($Remaining + $ReserveBytes)) {
        $copyState.Paused = $true
        Send-FileProgress 'waiting_space' $copyState.Done
        throw '共享空间不足，保留断点，等待下次推送'
    }
}

function Copy-Resumable([IO.Stream]$SourceStream, [IO.Stream]$OutputStream, [long]$Length) {
    $buffer = [byte[]]::new($ChunkSize)
    $timer = [Diagnostics.Stopwatch]::StartNew()
    if ($OutputStream.Length -gt $Length) { $OutputStream.SetLength(0) }
    # 共享上的旧断点不可信。核对全部已有字节，从第一个不匹配的块重新写入。
    if ($OutputStream.Length) {
        Send-FileProgress 'checking' 0
        $prior = [byte[]]::new($ChunkSize)
        $hash = [Security.Cryptography.SHA256]::Create()
        try {
            while ($copyState.Done -lt $OutputStream.Length) {
                $n = [int][Math]::Min([long]$ChunkSize, ($OutputStream.Length - $copyState.Done))
                foreach ($pair in @(@($SourceStream,$buffer), @($OutputStream,$prior))) {
                    $offset = 0
                    while ($offset -lt $n) {
                        $read = $pair[0].Read($pair[1], $offset, ($n - $offset))
                        if (-not $read) { throw '核对断点时文件长度变化' }
                        $offset += $read
                    }
                }
                if ([Convert]::ToBase64String($hash.ComputeHash($buffer,0,$n)) -cne
                    [Convert]::ToBase64String($hash.ComputeHash($prior,0,$n))) {
                    $SourceStream.Position = $copyState.Done
                    $OutputStream.Position = $copyState.Done
                    $OutputStream.SetLength($copyState.Done)
                    break
                }
                $copyState.Done += $n
                if ($timer.Elapsed.TotalSeconds -ge 5) {
                    Send-FileProgress 'checking' $copyState.Done
                    $timer.Restart()
                }
            }
        } finally { $hash.Dispose() }
    }
    Assert-ShareSpace ($Length - $copyState.Done)
    $checked = $last = $copyState.Done
    Send-FileProgress 'copying' $last
    $timer.Restart()
    while (($n = $SourceStream.Read($buffer, 0, $buffer.Length)) -gt 0) {
        $OutputStream.Write($buffer, 0, $n)
        $copyState.Done += $n
        if ($copyState.Done - $checked -ge 256MB) {
            Assert-ShareSpace ($Length - $copyState.Done)
            $checked = $copyState.Done
        }
        if ($timer.Elapsed.TotalSeconds -ge 5) {
            Send-FileProgress 'copying' $copyState.Done (($copyState.Done - $last) / $timer.Elapsed.TotalSeconds)
            $last = $copyState.Done
            $timer.Restart()
        }
    }
    if ($copyState.Done -ne $Length) { throw '复制长度不符' }
}

function Normalize-Subdir([string]$Value) {
    $text = $Value.Trim().Replace('\', '/').Trim('/')
    if ([string]::IsNullOrEmpty($text)) { return "" }
    foreach ($part in $text.Split('/')) {
        if ($part -eq '' -or $part -eq '.' -or $part -eq '..') {
            Stop-Fatal "-Subdir 不合法（不能有 / 开头、空段或 ..）: $Value"
        }
        foreach ($ch in $part.ToCharArray()) {
            if ([int][char]$ch -lt 32) { Stop-Fatal "-Subdir 含有控制字符: $Value" }
        }
    }
    return $text
}

# ---------- 参数与路径校验 ----------

if ($IntervalSeconds -lt 0 -or ($IntervalSeconds -and ($Full -or $DryRun -or $Adopt))) {
    Stop-Fatal "常驻模式需正数间隔，不能与全量、认领或预览同时使用"
}
if ($IntervalSeconds) {
    $params = @{} + $PSBoundParameters
    $params.Remove('IntervalSeconds')
    while ($true) {
        & $PSCommandPath @params
        if ($LASTEXITCODE -eq 2) { exit 2 }
        Write-Log ("本轮退出码 {0}，{1} 秒后再次推送" -f $LASTEXITCODE, $IntervalSeconds)
        Start-Sleep -Seconds $IntervalSeconds
    }
}
$Source = [System.IO.Path]::GetFullPath($Source)
$Dest = [System.IO.Path]::GetFullPath($Dest)
if ([string]::IsNullOrWhiteSpace($Client)) {
    Stop-Fatal "-Client 不能为空（默认取 %COMPUTERNAME%）"
}
$Client = $Client.Trim()

if (-not [System.IO.Directory]::Exists($Source)) {
    Stop-Fatal "源目录不存在或不是目录: $Source"
}
if (-not [System.IO.Directory]::Exists($Dest)) {
    Stop-Fatal "投递目录不存在（SMB 没挂上 / 凭据没缓存？）: $Dest"
}
if ($Client -notmatch '^[A-Za-z0-9._-]+$' -or $Client -eq '.' -or $Client -eq '..') {
    Stop-Fatal "-Client 只能包含字母、数字、点、下划线、短横线，且不能是 . 或 .."
}

$srcFull = $Source.TrimEnd('\')

if ($Flat -and -not [string]::IsNullOrEmpty($Subdir)) {
    Stop-Fatal "-Subdir 和 -Flat 不能同时使用"
}
if ($Full -and $Adopt) {
    Stop-Fatal "-Full 和 -Adopt 不能同时使用"
}
if ($Flat) {
    $Subdir = ""
}
elseif (-not [string]::IsNullOrEmpty($Subdir)) {
    $Subdir = Normalize-Subdir $Subdir
    if ([string]::IsNullOrEmpty($Subdir)) {
        Stop-Fatal "-Subdir 不能为空（想放到 <Client>/ 下就直接用 -Flat）"
    }
}
else {
    $Subdir = Normalize-Subdir ([System.IO.Path]::GetFileName($srcFull))
    if ([string]::IsNullOrEmpty($Subdir) -or $Subdir -match '^[A-Za-z]:$') {
        Stop-Fatal "源目录是根目录，请用 -Subdir 指定共享里的目录名"
    }
}

$shareRoot = $Dest.TrimEnd('\')
if ($Queue) {
    if ([System.IO.Path]::IsPathRooted($Queue) -or $Queue.Contains(':')) {
        Stop-Fatal "-Queue 必须是共享内的相对路径"
    }
    $segment = Normalize-Subdir $Queue
    if (-not $segment) { Stop-Fatal "-Queue 不能为空" }
    $Dest = Join-Path $Dest $segment
}
$destFull = $Dest.TrimEnd('\')
if ($destFull.Equals($srcFull, [System.StringComparison]::OrdinalIgnoreCase) -or
    $destFull.StartsWith($srcFull + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
    Stop-Fatal "投递目录不能位于源目录里面"
}

$Layout = if ($Subdir) { "{0}::{1}/{2}" -f $destFull, $Client, $Subdir } else { "{0}::{1}" -f $destFull, $Client }
$Base = Join-Path $Dest $Client
if ($Transfer) {
    if ($DryRun -or $Adopt -or $Full -or $ReceiptConfig -or $Transfer.Id -cnotmatch '^[0-9a-f]{20}$') {
        Stop-Fatal '转存仅适用于受管目录'
    }
    $Base = Join-Path $Base ("转存-" + $Transfer.Id)
    $batchId = [guid]::NewGuid().ToString('N')
}
elseif ($Subdir) {
    $Base = Join-Path $Base ($Subdir.Replace('/', '\'))
}
try {
    [System.IO.Directory]::CreateDirectory($Base) | Out-Null
}
catch {
    Stop-Fatal "投递目录不可写（检查共享权限）: $Base : $($_.Exception.Message)"
}
Write-Log ("目标目录：{0}" -f $Base)

if (-not [System.IO.Directory]::Exists($StateDir)) {
    try { [System.IO.Directory]::CreateDirectory($StateDir) | Out-Null }
    catch { Stop-Fatal "清单目录不可写（可用 -StateDir 指定）: $StateDir : $($_.Exception.Message)" }
}
$ManifestPath = Join-Path $StateDir "$Client.json"
if ($Transfer) {
    if ($StateDir.StartsWith($srcFull + '\', [StringComparison]::OrdinalIgnoreCase) -or $StateDir -eq $srcFull) {
        Stop-Fatal '转存源目录不能包含本机清单'
    }
    $ManifestPath = Join-Path $StateDir ("transfer-" + $Transfer.Id + ".json")
}

# ---------- 读取已发送清单 ----------
# 清单按「布局」分开存：同一客户端推多个目录、或改了 -Subdir，互不影响。

$layouts = @{}
if ([System.IO.File]::Exists($ManifestPath)) {
    try {
        $json = [System.IO.File]::ReadAllText($ManifestPath, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
        if ($json.version -eq $ManifestVersion -and $null -ne $json.layouts) {
            foreach ($layoutProp in $json.layouts.PSObject.Properties) {
                $entry = @{}
                foreach ($prop in $layoutProp.Value.PSObject.Properties) {
                    $entry[$prop.Name] = @{
                        size  = [int64]$prop.Value.size
                        mtime = [int64]$prop.Value.mtime
                        queueTicks = [int64]$prop.Value.queueTicks
                        receipt = [string]$prop.Value.receipt
                        batch = [string]$prop.Value.batch
                    }
                }
                $layouts[$layoutProp.Name] = $entry
            }
        }
    }
    catch {
        Write-Log ("警告: 清单损坏，按首次运行全量处理: {0}" -f $_.Exception.Message)
        $layouts = @{}
    }
}
$FirstForLayout = -not $layouts.ContainsKey($Layout)
$AdoptMode = -not $Transfer -and ($Adopt -or ($FirstForLayout -and -not $Full))
if ($AdoptMode) {
    Write-Log "先检查目标里已有的文件（大小 + mtime 一致就认领，不重复复制）"
}
$files = @{}
if (-not $Full -and $layouts.ContainsKey($Layout)) {
    $files = $layouts[$Layout]
}
$layouts[$Layout] = $files

# 读取共享里的删除标记（可能还包含上一轮服务端没处理掉的路径）
$TombstonePath = Join-Path $Base $Tombstone
$pending = [System.Collections.Generic.HashSet[string]]::new()
if (-not $Transfer -and [System.IO.File]::Exists($TombstonePath)) {
    try {
        $tj = [System.IO.File]::ReadAllText($TombstonePath, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
        if ($tj -is [string]) {
            if ($tj) { $null = $pending.Add($tj) }
        }
        elseif ($null -ne $tj) {
            foreach ($x in $tj) {
                if ($x -is [string] -and $x) { $null = $pending.Add($x) }
            }
        }
    }
    catch {
        Write-Log ("警告: 读取删除标记失败，按空处理: {0}" -f $_.Exception.Message)
    }
}

# ---------- 扫描并发送 ----------

$seen = [System.Collections.Generic.HashSet[string]]::new()
$total = 0; $sent = 0; $skipped = 0; $adopted = 0; $adoptedFixed = 0; $failed = 0
$sourceBytes = [int64]0
$sentBytes = [int64]0
$receiptsOk = $false
if ($ReceiptConfig) {
    $receiptsOk = Read-Receipts
    if (-not $receiptsOk) { $failed++ }
}
$srcPrefix = $srcFull + '\'

# 转存仅用本机清单发起查询，清理对象始终来自下方重新扫描的授权目录。
$confirmed = @{}
if ($Transfer) {
    $http = $Transfer.Request
    $keys = @($files.Keys | Where-Object {
        $files[$_].batch -cmatch '^[0-9a-f]{32}$' -and -not ($_.Split('/') | Where-Object { $_ -in $ExcludeNames })
    })
    for ($start = 0; $start -lt $keys.Count; $start += 128) {
        $end = [Math]::Min($start + 128, $keys.Count)
        $rows = @(for ($i = $start; $i -lt $end; $i++) {
            $key = $keys[$i]
            @{ rel = $key; batch = $files[$key].batch; size = $files[$key].size }
        })
        $query = @{ transfers = $Transfer.Allowed; revision = $Transfer.Revision
            urgent = $Monitor.Urgent; check = @{ id = $Transfer.Id; files = $rows } } | ConvertTo-Json -Depth 6 -Compress
        $response = Invoke-RestMethod @http -Body ([Text.Encoding]::UTF8.GetBytes($query))
        if ($response.hashes.Count -ne $rows.Count) { Stop-Fatal '转存回执数量不符' }
        for ($i = $start; $i -lt $end; $i++) {
            $confirmed[$keys[$i]] = $response.hashes[$i - $start]
        }
    }
}

foreach ($file in Get-FilesRecursive $srcFull) {
    $name = $file.Name
    if ($name -like '*.qm-managed*' -or $name -like '*.qm-receipt*' -or $name -like 'quantumark-*.qm-access*.json' -or $name -in @('qm_push.py', 'qm_push.ps1', 'qm_push.command', 'qm_push.cmd', '.DS_Store', 'Thumbs.db', $Tombstone) -or
        $name.StartsWith('._') -or $name.StartsWith('.Trash') -or
        $name.EndsWith('.tmp') -or $name.EndsWith('.part') -or $name.EndsWith('.bmpart')) {
        continue
    }

    $total++
    $rel = $file.FullName.Substring($srcPrefix.Length).Replace('\', '/')
    $null = $seen.Add($rel)
    $null = $pending.Remove($rel)  # 文件又回来了：取消之前的删除

    $size = 0
    $mtime = [int64]0
    try {
        $size = [int64]$file.Length
        $mtime = [int64]$file.LastWriteTimeUtc.Ticks
    }
    catch {
        Stop-Fatal ("读取 {0} 失败，本轮停止，不同步删除: {1}" -f $file.FullName, $_.Exception.Message)
    }

    $sourceBytes += $size
    $target = Join-Path $Base $rel.Replace('/', '\')
    if ($Transfer) {
        $prev = $files[$rel]
        $fileBatch = $batchId
        $suffix = ($Subdir + '/' + $rel).Replace('/', '\')
        if ($confirmed.ContainsKey($rel) -and $prev.size -eq $size -and $prev.mtime -eq $mtime) {
            $fileBatch = $prev.batch
            if ($confirmed[$rel]) {
                try {
                    $parent = $file.Directory
                    while ($null -ne $parent) {
                        if ($parent.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw '路径已变化' }
                        $parent = $parent.Parent
                    }
                    $hash = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA1 -ErrorAction Stop).Hash
                    $file.Refresh()
                    if (-not $file.Exists -or ($file.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
                        $file.Length -ne $size -or $file.LastWriteTimeUtc.Ticks -ne $mtime -or
                        $hash -notmatch '^[0-9a-f]{40}$' -or $hash -ne $confirmed[$rel]) {
                        throw '源文件已变化'
                    }
                    [IO.File]::Delete($file.FullName)
                    Send-FileProgress 'confirmed' $size
                    $CapacityBatch.Removed = [long]$CapacityBatch.Removed + 1
                    $total--
                    $sourceBytes -= $size
                } catch {
                    $failed++
                    Write-Log '转存核对或删除失败，保留原件并在下轮重试'
                }
                $files.Remove($rel)
                continue
            }
            $oldTarget = Join-Path (Join-Path $Base $prev.batch) $suffix
            if ([IO.File]::Exists($oldTarget)) { continue }
            if ($prev.receipt -ne 'copying') { $fileBatch = $batchId }
        }
        $target = Join-Path (Join-Path $Base $fileBatch) $suffix
    }
    elseif ($AdoptMode) {
        $exact = $false
        $bySize = $false
        try {
            $dst = [System.IO.FileInfo]::new($target)
            if ($dst.Exists -and $dst.Length -eq $size) {
                if ([Math]::Abs($dst.LastWriteTimeUtc.Ticks - $mtime) -le [System.TimeSpan]::TicksPerSecond) {
                    $exact = $true
                }
                else {
                    $bySize = $true
                }
            }
        }
        catch { }
        if ($exact -or $bySize) {
            if ($bySize) {
                if ($DryRun) {
                    Write-Log ("[dry-run] 认领 {0}（按大小，mtime 会校正）" -f $rel)
                }
                else {
                    try {
                        [System.IO.File]::SetLastWriteTimeUtc($target, $file.LastWriteTimeUtc)
                        $adoptedFixed++
                    }
                    catch {
                        Write-Log ("警告: {0} 认领后校正 mtime 失败: {1}" -f $rel, $_.Exception.Message)
                    }
                }
            }
            elseif ($DryRun) {
                Write-Log ("[dry-run] 认领 {0}" -f $rel)
            }
            $files[$rel] = @{ size = $size; mtime = $mtime; receipt = 'pending' }
            if ($ReceiptConfig -and -not $DryRun -and [System.IO.File]::Exists($target)) {
                $files[$rel].queueTicks = [System.IO.File]::GetLastWriteTimeUtc($target).Ticks
            }
            $adopted++
            continue
        }
    }
    else {
        $prev = $files[$rel]
        if (-not $Full -and $null -ne $prev -and $prev.size -eq $size -and $prev.mtime -eq $mtime) {
            if (-not $receiptsOk -or $prev.receipt -in @('confirmed', 'quarantined') -or
                (Test-Path -LiteralPath $target)) {
                $skipped++
                continue
            }
            Write-Log ("回执未确认且中转副本缺失，补发 {0}" -f $rel)
        }
    }

    if ($DryRun) {
        Write-Log ("[dry-run] 发送 {0}（{1} 字节）" -f $rel, $size)
        $sent++
        $sentBytes += $size
        continue
    }

    $copyState = @{ Done = 0L; Paused = $false }
    $part = "$target.part"
    try {
        [System.IO.Directory]::CreateDirectory([System.IO.Path]::GetDirectoryName($target)) | Out-Null

        if ($Transfer -and ($size -ge 64MB -or $Monitor.Urgent -contains $Transfer.Id)) {
            # 在写入前持久化批次，进程被终止后仍能定位原断点。
            $files[$rel] = @{ size = $size; mtime = $mtime; receipt = 'copying'; batch = $fileBatch }
            Save-Manifest
        }
        $in = [System.IO.File]::OpenRead($file.FullName)
        try {
            $out = [System.IO.File]::Open($part, [System.IO.FileMode]::OpenOrCreate, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None)
            try {
                Copy-Resumable $in $out $size
                if ($Fsync) { $out.Flush($true) }
            }
            finally { $out.Dispose() }
        }
        finally { $in.Dispose() }

        [System.IO.File]::SetLastWriteTimeUtc($part, $file.LastWriteTimeUtc)

        # rename 前再确认源文件没在被写；否则这一份可能是半新旧混合
        $now = [System.IO.FileInfo]::new($file.FullName)
        if ($now.Length -ne $size -or $now.LastWriteTimeUtc.Ticks -ne $mtime) {
            Remove-Item -LiteralPath $part -Force -ErrorAction SilentlyContinue
            throw "文件在复制过程中发生变化"
        }

        $queueTicks = if ($ReceiptConfig) { [System.IO.File]::GetLastWriteTimeUtc($part).Ticks } else { $mtime }
        Move-Item -LiteralPath $part -Destination $target -Force
        $files[$rel] = @{ size = $size; mtime = $mtime; queueTicks = $queueTicks; receipt = 'pending' }
        if ($Transfer) { $files[$rel].batch = $fileBatch }
        if ($Transfer -and $file.LastWriteTimeUtc.AddSeconds(121) -gt $CapacityBatch.ReadyAt) {
            $CapacityBatch.ReadyAt = $file.LastWriteTimeUtc.AddSeconds(121)
        }
        Send-FileProgress 'queued' $size
        $sent++
        $sentBytes += $size
        Write-Log ("已发送 {0}（{1} 字节）" -f $rel, $size)
        if (($sent % $SaveEvery) -eq 0) { Save-Manifest }
    }
    catch {
        $failed++
        if ($copyState.Paused) {
            Write-Log '共享空间不足，本轮暂停，不处理后续文件或同步删除'
            Save-Manifest
            exit 1
        }
        Send-FileProgress 'failed' $copyState.Done
        Write-Log ("错误: 写入 {0} 失败: {1}" -f $rel, $_.Exception.Message)
        continue
    }
}

# 删除：清单里记过、本次源端没看到的文件 → 写删除标记，服务端下一轮删云端
$deleted = @($files.Keys | Where-Object {
    -not $seen.Contains($_) -and -not ($_.Split('/') | Where-Object { $_ -in $ExcludeNames })
})
if (-not $Transfer -and $deleted.Count -gt 0) {
    foreach ($rel in $deleted) {
        $null = $pending.Add($rel)
        if ($DryRun) {
            Write-Log ("[dry-run] 将删除云端 {0}" -f $rel)
            continue
        }
        # 顺手删掉共享里还没上传的副本，免得服务端先传再删
        $target = Join-Path $Base $rel.Replace('/', '\')
        Remove-Item -LiteralPath $target -Force -ErrorAction SilentlyContinue
    }
    if ($DryRun) {
        Write-Log ("检测到 {0} 个文件已删除（dry-run，不写标记）" -f $deleted.Count)
    }
    else {
        Write-Log ("检测到 {0} 个文件已删除，写入删除标记" -f $deleted.Count)
    }
}

$markerOk = $true
if (-not $Transfer -and -not $DryRun) {
    try {
        if ($pending.Count -eq 0) {
            if ([System.IO.File]::Exists($TombstonePath)) {
                Remove-Item -LiteralPath $TombstonePath -Force
            }
        }
        else {
            $arr = @($pending | Sort-Object)
            $json = '[' + (($arr | ForEach-Object { $_ | ConvertTo-Json -Compress }) -join ',') + ']'
            $tmp = "$TombstonePath.tmp"
            [System.IO.File]::WriteAllText($tmp, $json, [System.Text.UTF8Encoding]::new($false))
            Move-Item -LiteralPath $tmp -Destination $TombstonePath -Force
        }
    }
    catch {
        $markerOk = $false
        $failed++
        Write-Log ("错误: 写删除标记失败（{0}）: {1}" -f $TombstonePath, $_.Exception.Message)
    }
}
if ($markerOk) {
    foreach ($rel in $deleted) {
        $files.Remove($rel)
    }
}

if (-not $DryRun) {
    try { Save-Manifest }
    catch {
        $failed++
        Write-Log ("错误: 保存清单失败（{0}）: {1}" -f $ManifestPath, $_.Exception.Message)
    }
}

# 与 Python 客户端共用空文件协议。仅所有源目录都成功时发布一次。
if (-not $DryRun -and $failed -eq 0) {
    $CapacityBatch.Bytes += $sourceBytes
    $CapacityBatch.Files += $total
    # 受管脚本另报实际投递量，未变化的文件只计入扫描量。
    $CapacityBatch.Sent = [long]$CapacityBatch.Sent + $sent
    $CapacityBatch.SentBytes = [long]$CapacityBatch.SentBytes + $sentBytes
    $CapacityBatch.Remaining--
    if ($CapacityBatch.Remaining -eq 0) {
        try {
            $deviceRoot = Join-Path $Dest $Client
            [IO.Directory]::CreateDirectory($deviceRoot) | Out-Null
            $stamp = ([DateTime]::UtcNow.Ticks - 621355968000000000L) * 100L
            $marker = Join-Path $deviceRoot ".qm-capacity-v1-$stamp-$($CapacityBatch.Bytes)-$($CapacityBatch.Files).tmp"
            [IO.File]::Open($marker, [IO.FileMode]::CreateNew).Dispose()
            Write-Log ("已上报本地容量：{0} 个文件，{1} 字节" -f $CapacityBatch.Files, $CapacityBatch.Bytes)
        } catch {
            Write-Log ("警告：容量上报失败，已发送的文件不受影响：{0}" -f $_.Exception.Message)
        }
    }
}

if ($receiptsOk) {
    $counts = @{ confirmed = 0; pending = 0; retrying = 0; quarantined = 0 }
    foreach ($item in $files.Values) { $counts[$item.receipt]++ }
    Write-Log ("回执：已确认 {0}，待确认 {1}，重试中 {2}，已隔离 {3}" -f $counts.confirmed, $counts.pending, $counts.retrying, $counts.quarantined)
}
Write-Log ("完成：扫描 {0}，发送 {1}（{2} 字节），认领 {3}（校正 mtime {4}），未变化 {5}，失败 {6}" -f $total, $sent, $sentBytes, $adopted, $adoptedFixed, $skipped, $failed)
if ($failed -gt 0) { exit 1 }
exit 0
