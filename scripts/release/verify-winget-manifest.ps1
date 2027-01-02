param(
  [Parameter(Mandatory = $true)]
  [string]$ManifestDir,

  [Parameter(Mandatory = $true)]
  [string]$ZipPath,

  [Parameter(Mandatory = $true)]
  [string]$BinaryName,

  [Parameter(Mandatory = $true)]
  [string]$PackageId,

  [switch]$RequireSigned,
  [string]$ExpectedPublisher = "PwrDrvr LLC"
)

$ErrorActionPreference = "Stop"

$resolvedManifestDir = (Resolve-Path -LiteralPath $ManifestDir).Path
$resolvedZip = (Resolve-Path -LiteralPath $ZipPath).Path
$zipLeaf = Split-Path -Leaf $resolvedZip
$zipDir = Split-Path -Parent $resolvedZip

winget validate --manifest $resolvedManifestDir
if ($LASTEXITCODE -ne 0) {
  throw "WinGet manifest validation failed for $resolvedManifestDir."
}

$workDir = $null
$server = $null
$packageInstalled = $false
$localManifestsEnabledByUs = $false

try {
  $settingsRaw = (& winget settings export) -join "`n"
  $localManifestsWasEnabled = $false
  if ($LASTEXITCODE -eq 0 -and -not [string]::IsNullOrWhiteSpace($settingsRaw)) {
    try {
      $exported = $settingsRaw | ConvertFrom-Json
      if ($exported.adminSettings.LocalManifestFiles -eq $true) {
        $localManifestsWasEnabled = $true
      }
    } catch {
      # If settings JSON cannot be parsed, treat LocalManifestFiles as disabled.
      $localManifestsWasEnabled = $false
    }
  }

  if (-not $localManifestsWasEnabled) {
    winget settings --enable LocalManifestFiles
    if ($LASTEXITCODE -ne 0) {
      throw "Failed to enable LocalManifestFiles in WinGet settings."
    }
    $localManifestsEnabledByUs = $true
  }

  # Create a loopback-only copy of the manifest directory so `winget install`
  # fetches strictly from our verified local archive instead of public GitHub URLs.
  $workDir = Join-Path ([System.IO.Path]::GetTempPath()) ("winget-verify-" + [System.Guid]::NewGuid().ToString("N"))
  $localManifestDir = Join-Path $workDir "manifest"
  New-Item -ItemType Directory -Force $localManifestDir | Out-Null

  $port = 18000 + (Get-Random -Minimum 100 -Maximum 900)
  $serverScript = @"
import http.server, socketserver, os
os.chdir(r'''$zipDir''')
class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args): pass
with socketserver.TCPServer(('127.0.0.1', $port), Quiet) as httpd:
    httpd.serve_forever()
"@
  $serverPath = Join-Path $workDir "serve.py"
  Set-Content -LiteralPath $serverPath -Value $serverScript -Encoding utf8

  foreach ($file in Get-ChildItem -LiteralPath $resolvedManifestDir -File) {
    $content = Get-Content -LiteralPath $file.FullName -Raw
    $rewritten = [regex]::Replace(
      $content,
      'https://github\.com/[^\s]+/' + [regex]::Escape($zipLeaf),
      "http://127.0.0.1:$port/$zipLeaf"
    )
    Set-Content -LiteralPath (Join-Path $localManifestDir $file.Name) -Value $rewritten -Encoding utf8
  }

  winget validate --manifest $localManifestDir
  if ($LASTEXITCODE -ne 0) {
    throw "Loopback WinGet manifest validation failed."
  }

  $server = Start-Process -FilePath "python" -ArgumentList @($serverPath) -PassThru -NoNewWindow
  Start-Sleep -Seconds 2

  winget install --manifest $localManifestDir --scope user --silent --accept-package-agreements --accept-source-agreements --disable-interactivity
  if ($LASTEXITCODE -ne 0) {
    throw "WinGet portable install failed with exit code $LASTEXITCODE."
  }
  $packageInstalled = $true

  $linksDir = Join-Path $env:LOCALAPPDATA "Microsoft\WinGet\Links"
  $installedLink = Join-Path $linksDir "$BinaryName.exe"
  if (-not (Test-Path -LiteralPath $installedLink)) {
    throw "Expected portable shim not found at $installedLink."
  }

  # Resolve the exact executable reached through the WinGet portable link and
  # confirm it lives under the expected package's installation directory.
  $linkItem = Get-Item -LiteralPath $installedLink -Force
  $rawTarget = $linkItem.Target
  if ($rawTarget -is [array]) {
    $rawTarget = $rawTarget[0]
  }
  if ([string]::IsNullOrWhiteSpace([string]$rawTarget)) {
    throw "WinGet link $installedLink did not expose a target executable path."
  }
  $resolvedTarget = if ([System.IO.Path]::IsPathRooted([string]$rawTarget)) {
    [System.IO.Path]::GetFullPath([string]$rawTarget)
  } else {
    [System.IO.Path]::GetFullPath((Join-Path $linksDir ([string]$rawTarget)))
  }
  if (-not (Test-Path -LiteralPath $resolvedTarget -PathType Leaf)) {
    throw "Resolved WinGet link target does not exist: $resolvedTarget"
  }

  $packagesRoot = [System.IO.Path]::GetFullPath((Join-Path $env:LOCALAPPDATA "Microsoft\WinGet\Packages"))
  $expectedPkgPrefix = (Join-Path $packagesRoot "${PackageId}_")
  if (-not $resolvedTarget.StartsWith($expectedPkgPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "WinGet link $installedLink resolves to unexpected package path $resolvedTarget (expected prefix $expectedPkgPrefix)."
  }

  $versionOutput = & $installedLink --version
  if ($LASTEXITCODE -ne 0) {
    throw "Installed $BinaryName.exe --version failed with exit code $LASTEXITCODE."
  }
  Write-Host "WinGet installed binary version: $versionOutput"

  if ($RequireSigned) {
    $sig = Get-AuthenticodeSignature -LiteralPath $resolvedTarget
    if ($sig.Status -ne [System.Management.Automation.SignatureStatus]::Valid -or
        -not $sig.SignerCertificate.Subject.StartsWith("CN=$ExpectedPublisher,")) {
      throw "Installed $resolvedTarget failed Authenticode verification: $($sig.Status) ($($sig.SignerCertificate.Subject))"
    }
    Write-Host "Verified Authenticode signature on $resolvedTarget ($($sig.SignerCertificate.Subject))"
  }

  winget uninstall --id $PackageId --exact --silent --accept-source-agreements --disable-interactivity
  if ($LASTEXITCODE -ne 0) {
    throw "WinGet uninstall failed for $PackageId."
  }
  $packageInstalled = $false
} finally {
  if ($packageInstalled) {
    Write-Warning "Cleaning up installed WinGet package $PackageId after verification failure."
    try {
      winget uninstall --id $PackageId --exact --silent --accept-source-agreements --disable-interactivity | Out-Null
    } catch {
      Write-Warning "Best-effort uninstall of $PackageId failed: $_"
    }
  }
  if ($localManifestsEnabledByUs) {
    try {
      winget settings --disable LocalManifestFiles | Out-Null
    } catch {
      Write-Warning "Best-effort restore of LocalManifestFiles failed: $_"
    }
  }
  if ($server -and -not $server.HasExited) {
    Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue
  }
  if ($workDir -and (Test-Path -LiteralPath $workDir)) {
    Remove-Item -LiteralPath $workDir -Recurse -Force -ErrorAction SilentlyContinue
  }
}

Write-Host "WinGet manifest validation, loopback portable install, and uninstall succeeded."
