# Gives a Windows guest its host's way to the internet (src/hostnet.rs): the proxy settings and the
# certificates to trust in the argument, base64 of `name=value` lines and then PEM certificates.
# Run as agent at each start, with nothing to do when they are the ones the guest has. What an
# earlier start gave and the argument doesn't hold is taken back. What the user set instead stays.
param([string]$Given = '')
$ErrorActionPreference = 'Stop'
$dir = "$env:ProgramData\agentpc"
$state = "$dir\host-network.txt"
$pem = "$dir\host-network.pem"
$machine = 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment'
$internet = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Internet Settings'

function Read-Settings([string]$Encoded) {
    $text = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($Encoded))
    $found = @{ Proxies = @{}; Pem = ''; Certificates = @(); Servers = ''; Direct = '' }
    foreach ($m in [regex]::Matches($text, '(?m)^([a-z]+_proxy)=(.*?)\r?$')) {
        $found.Proxies[$m.Groups[1].Value] = $m.Groups[2].Value
    }
    foreach ($m in [regex]::Matches($text, '(?s)-----BEGIN CERTIFICATE-----(.*?)-----END CERTIFICATE-----')) {
        # One that isn't a certificate after all must not keep the others away.
        try {
            $der = [Convert]::FromBase64String(($m.Groups[1].Value -replace '\s'))
            $found.Certificates += New-Object Security.Cryptography.X509Certificates.X509Certificate2 -ArgumentList (, $der)
            $found.Pem += $m.Value + "`n"
        } catch { }
    }
    # For the desktop's programs: Windows knows no login in a proxy's address, and no other kind.
    $found.Servers = @(foreach ($scheme in 'http', 'https') {
        if ($found.Proxies["${scheme}_proxy"] -match '^http://([^@/]+)$') { "$scheme=$($Matches[1])" }
    }) -join ';'
    # A domain's name stands for what is under it too, which is `*.corp` here. A network such as
    # 10.0.0.0/8 can't be named.
    $direct = foreach ($name in "$($found.Proxies['no_proxy'])".Split(',')) {
        $name = $name.Trim()
        if (-not $name -or $name -match '/' -or $name -eq '::1') { continue }
        if ($name -eq 'localhost' -or $name -match '^[0-9.]+$|[*:]') { $name; continue }
        $name = $name -replace '^\.'
        $name; "*.$name"
    }
    $found.Direct = (@($direct) + '<local>' | Select-Object -Unique) -join ';'
    if ($found.Proxies.ContainsKey('no_proxy')) { $found.Proxies['no_proxy'] += ",$env:COMPUTERNAME" }
    $found
}

function Get-Value($Path, $Name) { "$((Get-ItemProperty -Path $Path -ErrorAction SilentlyContinue).$Name)" }

# The machine's environment variables that settings stand for.
function Get-Variables($Settings) {
    $all = @{}
    foreach ($p in $Settings.Proxies.GetEnumerator()) { $all[$p.Key.ToUpper()] = $p.Value }
    if ($Settings.Pem) { $all['NODE_EXTRA_CA_CERTS'] = $pem }
    $all
}

$had = if (Test-Path $state) { [IO.File]::ReadAllText($state) } else { '' }
if ($had -eq $Given) { return }
$roots = New-Object Security.Cryptography.X509Certificates.X509Store -ArgumentList 'Root', 'LocalMachine'
$roots.Open('ReadWrite')

# --- take back the last ones ---
if ($had) {
    $old = Read-Settings $had
    foreach ($c in $old.Certificates) { $roots.Remove($c) }
    foreach ($v in (Get-Variables $old).GetEnumerator()) {
        if ((Get-Value $machine $v.Key) -eq $v.Value) { Remove-ItemProperty -Path $machine -Name $v.Key }
    }
    if ($old.Servers -and (Get-Value $internet 'ProxyServer') -eq $old.Servers) {
        Set-ItemProperty -Path $internet -Name ProxyEnable -Value 0 -Type DWord
        foreach ($name in 'ProxyServer', 'ProxyOverride') {
            Remove-ItemProperty -Path $internet -Name $name -ErrorAction SilentlyContinue
        }
    }
    if ($old.Servers -and "$(netsh winhttp show proxy)".Contains($old.Servers)) { netsh winhttp reset proxy | Out-Null }
    Remove-Item $state, $pem -Force -ErrorAction SilentlyContinue
}
if (-not $Given) { $roots.Close(); return }

# Written first: a run cut short is then taken back by the next one, which finds other settings.
New-Item -ItemType Directory -Path $dir -Force | Out-Null
[IO.File]::WriteAllText($state, $Given + ' ')
$new = Read-Settings $Given

# --- the certificates ---
foreach ($c in $new.Certificates) { $roots.Add($c) }
$roots.Close()
if ($new.Pem) { [IO.File]::WriteAllText($pem, $new.Pem) }

# --- the environment of new logins ---
foreach ($v in (Get-Variables $new).GetEnumerator()) {
    if (-not (Get-Value $machine $v.Key)) { Set-ItemProperty -Path $machine -Name $v.Key -Value $v.Value }
}

# --- the desktop's programs and PowerShell, then services: neither looks at the environment ---
if ($new.Servers) {
    if ((Get-Value $internet 'ProxyEnable') -ne '1') {
        Set-ItemProperty -Path $internet -Name ProxyServer -Value $new.Servers
        Set-ItemProperty -Path $internet -Name ProxyOverride -Value $new.Direct
        Set-ItemProperty -Path $internet -Name ProxyEnable -Value 1 -Type DWord
    }
    # Its words are in the user's language, but only with a proxy is there a port.
    if ("$(netsh winhttp show proxy)" -notmatch ':\d+') {
        netsh winhttp set proxy "proxy-server=$($new.Servers)" "bypass-list=$($new.Direct)" | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "netsh winhttp set proxy exited $LASTEXITCODE" }
    }
}

[IO.File]::WriteAllText($state, $Given)
