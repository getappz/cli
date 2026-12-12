# Installs appz-code from a GitHub release:  irm https://code.appz.dev/install.ps1 | iex
# APPZ_CODE_VERSION pins a version; APPZ_CODE_BIN_DIR, APPZ_CODE_NO_PATH and
# APPZ_CODE_RELEASE_BASE_URL change where it installs from and to.
& {
  $ErrorActionPreference = "Stop"
  $ProgressPreference = "SilentlyContinue"
  $repo = "getappz/cli"
  $base = if ($env:APPZ_CODE_RELEASE_BASE_URL) { $env:APPZ_CODE_RELEASE_BASE_URL.TrimEnd("/") } else { "https://github.com/$repo/releases/download" }
  $appHome = if ($env:T3CODE_HOME) { $env:T3CODE_HOME } else { Join-Path $HOME ".appz" }
  $binDir = if ($env:APPZ_CODE_BIN_DIR) { $env:APPZ_CODE_BIN_DIR } else { Join-Path $HOME ".local\bin" }

  $version = $env:APPZ_CODE_VERSION
  if (-not $version) {
    # The repository also releases the appz CLI, so "latest" is not ours to read.
    $releases = Invoke-RestMethod "https://api.github.com/repos/$repo/releases?per_page=100" -Headers @{ "User-Agent" = "appz-code-install" }
    $release = $releases | Where-Object { $_.tag_name -like "appz-code-v*" -and -not $_.draft -and -not $_.prerelease } | Select-Object -First 1
    if (-not $release) { throw "appz-code has no published release yet." }
    $version = $release.tag_name.Substring("appz-code-v".Length)
  }

  # Windows on Arm runs the x64 build.
  $archive = "appz-code-$version-win32-x64.zip"
  $app = Join-Path $appHome "runtime\standalone\$version"
  $staging = Join-Path ([IO.Path]::GetTempPath()) ("appz-code-" + [IO.Path]::GetRandomFileName())
  $callerBinDir = $env:T3CODE_INSTALL_BIN_DIR
  try {
    if (-not (Test-Path (Join-Path $app "client\index.html"))) {
      New-Item -ItemType Directory -Force $staging | Out-Null
      Write-Host "Downloading appz-code $version..."
      $from = "$base/appz-code-v$version"
      Invoke-WebRequest "$from/SHA256SUMS" -OutFile (Join-Path $staging "SHA256SUMS")
      Invoke-WebRequest "$from/$archive" -OutFile (Join-Path $staging $archive)
      $expected = Get-Content (Join-Path $staging "SHA256SUMS") |
        Where-Object { $_ -match "\s\*?$([regex]::Escape($archive))$" } |
        ForEach-Object { ($_ -split "\s+")[0] } | Select-Object -First 1
      $actual = (Get-FileHash -Algorithm SHA256 (Join-Path $staging $archive)).Hash
      if (-not $expected -or $actual -ne $expected) { throw "Checksum mismatch for $archive; nothing was installed." }
      Expand-Archive (Join-Path $staging $archive) -DestinationPath $staging
      $app = Join-Path $staging ($archive -replace "\.zip$")
    }
    # The app places itself and its command, so `appz-code update` and `uninstall` know them.
    $env:T3CODE_INSTALL_BIN_DIR = $binDir
    & (Join-Path $app "appz-code.exe") install | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "appz-code $version could not be installed." }
  } finally {
    $env:T3CODE_INSTALL_BIN_DIR = $callerBinDir
    Remove-Item -Recurse -Force $staging -ErrorAction SilentlyContinue
  }

  if (-not $env:APPZ_CODE_NO_PATH) {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if (($userPath -split ";") -notcontains $binDir) {
      [Environment]::SetEnvironmentVariable("Path", ((@($userPath, $binDir) | Where-Object { $_ }) -join ";"), "User")
      $env:Path = "$env:Path;$binDir"
      Write-Host "Added $binDir to your PATH. Terminals opened before now need reopening."
    }
  }
  Write-Host "Installed appz-code $version. To use this computer from anywhere:`n  appz-code serve --share"
}
