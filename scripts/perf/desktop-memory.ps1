# Windows process-tree sampler. Only reads counters, never opens an app or writes a file.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateRange(1, 2147483647)][int]$RootProcessId,
    [ValidateRange(1, 3600)][int]$Samples = 1,
    [ValidateRange(1, 300)][int]$IntervalSeconds = 3
)

$ErrorActionPreference = 'Stop'
$root = Get-Process -Id $RootProcessId
if ($root.ProcessName -ne 'personas-desktop') {
    throw "Expected personas-desktop at PID $RootProcessId"
}

for ($i = 0; $i -lt $Samples; $i++) {
    if ($i -gt 0) { Start-Sleep -Seconds $IntervalSeconds }
    $snapshot = Get-CimInstance -ClassName Win32_PerfFormattedData_PerfProc_Process -Property Name, IDProcess, CreatingProcessID, WorkingSetPrivate, WorkingSet, PrivateBytes
    if ($root.HasExited) { throw 'Personas exited during sampling' }
    $byParent = @{}
    $tree = @{}
    foreach ($proc in $snapshot) {
        $id = [int]$proc.IDProcess
        if ($id -eq $RootProcessId) { $tree[$id] = $proc }
        $parent = [int]$proc.CreatingProcessID
        $byParent[$parent] += @($proc)
    }
    if (!$tree.ContainsKey($RootProcessId)) { throw 'No performance counter for the requested PID' }
    $queue = [System.Collections.Generic.Queue[int]]::new()
    $queue.Enqueue($RootProcessId)
    while ($queue.Count) {
        foreach ($child in $byParent[$queue.Dequeue()]) {
            $id = [int]$child.IDProcess
            if ($id -gt 0 -and !$tree.ContainsKey($id)) {
                $tree[$id] = $child
                $queue.Enqueue($id)
            }
        }
    }
    $webviews = @($tree.Values | Where-Object { $_.Name -match '^msedgewebview2(#\d+)?$' })
    [pscustomobject]@{
        Timestamp = (Get-Date).ToString('o')
        RootPid = $RootProcessId
        Processes = $tree.Count
        WebViews = $webviews.Count
        HostPrivateMiB = [math]::Round($tree[$RootProcessId].WorkingSetPrivate / 1MB, 1)
        WebViewPrivateMiB = [math]::Round(($webviews | Measure-Object WorkingSetPrivate -Sum).Sum / 1MB, 1)
        TreePrivateMiB = [math]::Round(($tree.Values | Measure-Object WorkingSetPrivate -Sum).Sum / 1MB, 1)
        TreeCommitMiB = [math]::Round(($tree.Values | Measure-Object PrivateBytes -Sum).Sum / 1MB, 1)
        # Shared pages may appear in several processes. Use TreePrivateMiB for comparisons.
        TreeWorkingSetMiB = [math]::Round(($tree.Values | Measure-Object WorkingSet -Sum).Sum / 1MB, 1)
    }
}
