# Compiles the .NET code of PowerShell for this Windows. A new Windows comes with the compiled code of
# an older update, which it can't use, so each PowerShell compiles all it runs anew: 5 s at every start,
# on a fast computer. Windows itself would do this only after hours, and in every VM again.
# Not critical: without it, commands only start slower.
$ProgressPreference = 'SilentlyContinue'
$modules = 'Microsoft.PowerShell.Management', 'Microsoft.PowerShell.Utility', 'Microsoft.PowerShell.Security', 'CimCmdlets'
Import-Module $modules
# Loads what these need, too.
Get-CimInstance Win32_Process -Filter "ProcessId=$PID" | ConvertTo-Json -Depth 1 | Out-Null
$ngen = Join-Path ([Runtime.InteropServices.RuntimeEnvironment]::GetRuntimeDirectory()) 'ngen.exe'
$loaded = [AppDomain]::CurrentDomain.GetAssemblies() | Where-Object { $_.GlobalAssemblyCache } | ForEach-Object FullName
foreach ($name in $loaded) {
    $out = & $ngen install $name /NoDependencies /nologo
    if ($LASTEXITCODE -ne 0) { "not compiled: ${name}: $($out | Select-Object -Last 1)" }
}
# The rest of its list is for programs few VMs run, and would keep every new VM busy for a long time.
Get-ScheduledTask -TaskPath '\Microsoft\Windows\.NET Framework\' | Disable-ScheduledTask | Out-Null
exit 0
