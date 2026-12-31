# Compiles the .NET code of PowerShell for this Windows. A new Windows comes with the compiled code of
# an older update, which it can't use, so each PowerShell compiles all it runs anew: 5 s at every start,
# on a fast computer. Windows itself would do this only after hours, and in every VM again.
# Not critical: without it, commands only start slower.
$ProgressPreference = 'SilentlyContinue'
# What Windows would compile is mostly for programs few VMs run, and would keep this build and every
# new VM busy for a long time.
Get-ScheduledTask -TaskPath '\Microsoft\Windows\.NET Framework\' | Disable-ScheduledTask | Out-Null
$modules = 'Microsoft.PowerShell.Management', 'Microsoft.PowerShell.Utility', 'Microsoft.PowerShell.Security', 'CimCmdlets'
Import-Module $modules
# Loads what these need, too.
Get-CimInstance Win32_Process -Filter "ProcessId=$PID" | ConvertTo-Json -Depth 1 | Out-Null
$ngen = Join-Path ([Runtime.InteropServices.RuntimeEnvironment]::GetRuntimeDirectory()) 'ngen.exe'
# Those with compiled code that this PowerShell could use have it loaded, as <name>.ni.dll.
$native = (Get-Process -Id $PID).Modules.ModuleName
$missing = [AppDomain]::CurrentDomain.GetAssemblies() |
    Where-Object { $_.GlobalAssemblyCache -and "$($_.GetName().Name).ni.dll" -notin $native } |
    Sort-Object { (Get-Item $_.Location).Length } -Descending | ForEach-Object FullName
# One per processor at a time, the biggest first.
$todo = [Collections.Queue]::new()
$missing | ForEach-Object { $todo.Enqueue($_) }
$running = @()
while ($todo.Count -or $running.Count) {
    while ($todo.Count -and $running.Count -lt [Environment]::ProcessorCount) {
        $name = $todo.Dequeue()
        $p = Start-Process $ngen "install `"$name`" /NoDependencies /nologo /silent" -WindowStyle Hidden -PassThru
        $null = $p.Handle # or its exit code is lost
        $running += $p | Add-Member Compiles $name -PassThru
    }
    Start-Sleep -Milliseconds 200
    $done, $running = $running.Where({ $_.HasExited }, 'Split')
    $done | Where-Object ExitCode -ne 0 | ForEach-Object { "not compiled: $($_.Compiles) (exit code $($_.ExitCode))" }
}
exit 0
