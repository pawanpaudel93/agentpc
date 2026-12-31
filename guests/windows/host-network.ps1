# Gives a Windows guest its host's way to the internet (src/hostnet.rs): the proxy settings and the
# certificates to trust in the argument, base64 of `name=value` lines and then PEM certificates.
# Run as agent at each start, with nothing to do when they are the ones the guest has. What an
# earlier start gave and the argument doesn't hold is taken back.
param([string]$Given = '')
$ErrorActionPreference = 'Stop'
$dir = "$env:ProgramData\agentpc"
$state = "$dir\host-network.txt"
$pem = "$dir\host-network.pem"
$machine = 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment'
$internet = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Internet Settings'

function Read-Settings([string]$Encoded) {
    $text = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($Encoded))
    $found = @{ Proxies = @{}; Pem = ''; Certificates = @() }
    foreach ($m in [regex]::Matches($text, '(?m)^([a-z]+_proxy)=(.*?)\r?$')) {
        $found.Proxies[$m.Groups[1].Value] = $m.Groups[2].Value
    }
    foreach ($m in [regex]::Matches($text, '(?s)-----BEGIN CERTIFICATE-----(.*?)-----END CERTIFICATE-----')) {
        $found.Pem += $m.Value + "`n"
        $der = [Convert]::FromBase64String(($m.Groups[1].Value -replace '\s'))
        $found.Certificates += New-Object Security.Cryptography.X509Certificates.X509Certificate2 -ArgumentList (, $der)
    }
    $found
}

$had = if (Test-Path $state) { [IO.File]::ReadAllText($state) } else { '' }
if ($had -eq $Given) { return }
$roots = New-Object Security.Cryptography.X509Certificates.X509Store -ArgumentList 'Root', 'LocalMachine'
$roots.Open('ReadWrite')

# --- take back the last ones ---
if ($had) {
    $old = Read-Settings $had
    foreach ($c in $old.Certificates) { $roots.Remove($c) }
    foreach ($name in 'HTTP_PROXY', 'HTTPS_PROXY', 'NO_PROXY', 'NODE_EXTRA_CA_CERTS') {
        Remove-ItemProperty -Path $machine -Name $name -ErrorAction SilentlyContinue
    }
    Set-ItemProperty -Path $internet -Name ProxyEnable -Value 0 -Type DWord
    foreach ($name in 'ProxyServer', 'ProxyOverride') {
        Remove-ItemProperty -Path $internet -Name $name -ErrorAction SilentlyContinue
    }
    netsh winhttp reset proxy | Out-Null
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
if ($new.Pem) {
    [IO.File]::WriteAllText($pem, $new.Pem)
    Set-ItemProperty -Path $machine -Name NODE_EXTRA_CA_CERTS -Value $pem
}

# --- the environment of new logins ---
foreach ($p in $new.Proxies.GetEnumerator()) {
    Set-ItemProperty -Path $machine -Name $p.Key.ToUpper() -Value $p.Value
}

# --- the desktop's programs and PowerShell, then services: neither looks at the environment ---
$servers = foreach ($scheme in 'http', 'https') {
    # Windows knows no login in a proxy's address, and no other kind of proxy.
    if ($new.Proxies["${scheme}_proxy"] -match '^http://([^@/]+)$') { "$scheme=$($Matches[1])" }
}
if ($servers) {
    $servers = $servers -join ';'
    # `.corp` is `*.corp` here, and a network such as 10.0.0.0/8 can't be named.
    $direct = foreach ($name in "$($new.Proxies['no_proxy'])".Split(',')) {
        $name = $name.Trim()
        if ($name -and $name -notmatch '/' -and $name -ne '::1') { $name -replace '^\.', '*.' }
    }
    $direct = (@($direct) + '<local>' | Select-Object -Unique) -join ';'
    Set-ItemProperty -Path $internet -Name ProxyServer -Value $servers
    Set-ItemProperty -Path $internet -Name ProxyOverride -Value $direct
    Set-ItemProperty -Path $internet -Name ProxyEnable -Value 1 -Type DWord
    netsh winhttp set proxy "proxy-server=$servers" "bypass-list=$direct" | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "netsh winhttp set proxy exited $LASTEXITCODE" }
}

[IO.File]::WriteAllText($state, $Given)
