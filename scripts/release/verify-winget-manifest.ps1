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

winget settings --enable LocalManifestFiles
if ($LASTEXITCODE -ne 0) {
  throw "Failed to enable LocalManifestFiles in WinGet settings."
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
try {
  Start-Sleep -Seconds 2
  winget install --manifest $localManifestDir --scope user --silent --accept-package-agreements --accept-source-agreements --disable-interactivity
  if ($LASTEXITCODE -ne 0) {
    throw "WinGet portable install failed with exit code $LASTEXITCODE."
  }

  $linksDir = Join-Path $env:LOCALAPPDATA "Microsoft\WinGet\Links"
  $installedLink = Join-Path $linksDir "$BinaryName.exe"
  if (-not (Test-Path -LiteralPath $installedLink)) {
    throw "Expected portable shim not found at $installedLink."
  }

  $versionOutput = & $installedLink --version
  if ($LASTEXITCODE -ne 0) {
    throw "Installed $BinaryName.exe --version failed with exit code $LASTEXITCODE."
  }
  Write-Host "WinGet installed binary version: $versionOutput"

  if ($RequireSigned) {
    $pkgRoot = Join-Path $env:LOCALAPPDATA "Microsoft\WinGet\Packages"
    $installedExe = Get-ChildItem -LiteralPath $pkgRoot -Recurse -Filter "$BinaryName.exe" |
      Select-Object -First 1 -ExpandProperty FullName
    if (-not $installedExe) {
      throw "Could not locate installed $BinaryName.exe under $pkgRoot."
    }
    $sig = Get-AuthenticodeSignature -LiteralPath $installedExe
    if ($sig.Status -ne [System.Management.Automation.SignatureStatus]::Valid -or
        -not $sig.SignerCertificate.Subject.StartsWith("CN=$ExpectedPublisher,")) {
      throw "Installed $installedExe failed Authenticode verification: $($sig.Status) ($($sig.SignerCertificate.Subject))"
    }
    Write-Host "Verified Authenticode signature on $installedExe ($($sig.SignerCertificate.Subject))"
  }

  winget uninstall --id $PackageId --exact --silent --accept-source-agreements --disable-interactivity
  if ($LASTEXITCODE -ne 0) {
    throw "WinGet uninstall failed for $PackageId."
  }
} finally {
  if ($server -and -not $server.HasExited) {
    Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue
  }
  Remove-Item -LiteralPath $workDir -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host "WinGet manifest validation, loopback portable install, and uninstall succeeded."
