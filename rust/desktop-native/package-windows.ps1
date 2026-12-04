# Run from any directory. Cargo runs at the repository root to pick up its Windows build config.
$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw 'This development bundle is for Windows x64.' }

$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).ProviderPath
$manifest = Join-Path $PSScriptRoot 'Cargo.toml'
$runtime = 'backend.mjs', 'connection.mjs', 'fixture.mjs', 'native-thread.mjs', 'terminal-input.mjs', 'transcript.mjs'
$outputDir = Join-Path $root '.t3'
$destination = Join-Path $outputDir 't3-desktop-native-windows-x64.zip'
$temporary = Join-Path $outputDir ("t3-desktop-native-{0}.zip" -f [guid]::NewGuid())

Push-Location -LiteralPath $root
try {
    $packages = [Collections.Generic.HashSet[string]]::new()
    $binary = & cargo build --release --locked --features bundled-runtime --manifest-path $manifest --message-format json-render-diagnostics |
        ForEach-Object {
            $event = $_ | ConvertFrom-Json
            if ($event.reason -eq 'compiler-artifact') {
                [void]$packages.Add($event.package_id)
                if ($event.target.name -eq 't3-desktop-native' -and $event.executable) { $event.executable }
            } elseif ($event.reason -eq 'compiler-message' -and $event.message.rendered) {
                Write-Host $event.message.rendered
            }
        }
    if ($LASTEXITCODE -ne 0 -or -not $binary) { throw 'The native release executable did not build.' }

    $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($binary))
    try {
        $reader.BaseStream.Position = 0x3c
        $reader.BaseStream.Position = $reader.ReadInt32()
        if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) {
            throw 'Cargo built an executable that is not a Windows x64 PE. Check the configured target.'
        }
    } finally {
        $reader.Dispose()
    }

    $metadataJson = & cargo metadata --locked --features bundled-runtime --manifest-path $manifest --format-version 1 --filter-platform x86_64-pc-windows-msvc
    if ($LASTEXITCODE -ne 0) { throw 'Could not resolve Cargo dependency license sources.' }
    $metadata = $metadataJson | ConvertFrom-Json -Depth 100

    [void][IO.Directory]::CreateDirectory($outputDir)
    $archive = [IO.Compression.ZipFile]::Open($temporary, [IO.Compression.ZipArchiveMode]::Create)
    try {
        function Add-File($source, $name) {
            [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $source, $name)
        }
        function Get-Notices($directory) {
            Get-ChildItem -LiteralPath $directory -File | Where-Object {
                $_.Name -match '^(LICENSE|LICENCE|COPYING|COPYRIGHT|NOTICE|UNLICENSE|OFL|UFL|PATENTS|THIRD[-_]PARTY)([._ -]|$)'
            }
        }

        Add-File $binary 't3-desktop-native.exe'
        Add-File (Join-Path $root 'LICENSE') 'LICENSE'
        foreach ($file in $runtime) {
            Add-File (Join-Path $PSScriptRoot $file) "desktop-runtime/$file"
        }
        $inventory = [Collections.Generic.List[string]]::new()
        $templates = [Collections.Generic.HashSet[string]]::new()
        foreach ($package in $metadata.packages | Sort-Object name, version) {
            if (-not $packages.Contains($package.id) -or $package.id -eq $metadata.resolve.root) { continue }
            $packageDir = Split-Path -Parent $package.manifest_path
            $pkgName = "$($package.name)-$($package.version)"
            $inventory.Add("$pkgName  $($package.license)")
            $notices = @(Get-Notices $packageDir)
            if ($package.license_file) {
                $noticePath = [IO.Path]::GetFullPath($package.license_file, $packageDir)
                $notices += Get-Item -LiteralPath $noticePath
            }
            if ($package.source -like 'git+*') {
                $repository = [IO.DirectoryInfo]::new($packageDir)
                while ($repository -and -not (Test-Path -LiteralPath (Join-Path $repository.FullName '.git'))) {
                    $repository = $repository.Parent
                }
                if ($repository) {
                    foreach ($notice in Get-Notices $repository.FullName) {
                        if ($notice.DirectoryName -ne $packageDir) {
                            Add-File $notice.FullName "licenses/$pkgName/repository-$($notice.Name)"
                        } else {
                            $notices += $notice
                        }
                    }
                }
            }
            if ($package.name -eq 'epaint_default_fonts') {
                foreach ($notice in Get-ChildItem -LiteralPath (Join-Path $packageDir 'fonts') -Filter '*.txt' -File) {
                    Add-File $notice.FullName "licenses/$pkgName/fonts/$($notice.Name)"
                }
            }
            if ($package.name -eq 'craft-ui-contract') {
                Add-File (Join-Path $packageDir 'fonts/inter/OFL.txt') "licenses/$pkgName/fonts/Inter-OFL.txt"
                Add-File (Join-Path $packageDir 'icons/ATTRIBUTION.md') "licenses/$pkgName/icons/ATTRIBUTION.md"
                foreach ($set in 'carbon', 'lucide', 'phosphor', 'tabler') {
                    Add-File (Join-Path $packageDir "icons/$set/LICENSE") "licenses/$pkgName/icons/$set-LICENSE"
                }
            }
            foreach ($notice in $notices | Sort-Object Name -Unique) {
                Add-File $notice.FullName "licenses/$pkgName/$($notice.Name)"
            }
            foreach ($id in ($package.license -split '[\s()]+')) {
                if ($id -and $id -cnotin 'AND','OR','WITH') { [void]$templates.Add($id) }
            }
        }
        $writer = [IO.StreamWriter]::new($archive.CreateEntry('licenses/dependencies.txt').Open())
        try {
            foreach ($line in $inventory) { $writer.WriteLine($line) }
        } finally {
            $writer.Dispose()
        }
        foreach ($id in $templates | Sort-Object) {
            $template = Join-Path $root "third-party-licenses/spdx/v3.28.0/$id.json"
            if (-not (Test-Path -LiteralPath $template -PathType Leaf)) { continue }
            $text = (Get-Content -Raw -LiteralPath $template | ConvertFrom-Json).licenseText
            $writer = [IO.StreamWriter]::new($archive.CreateEntry("licenses/spdx/$id.txt").Open())
            try { $writer.WriteLine($text) } finally { $writer.Dispose() }
        }
    } finally {
        $archive.Dispose()
    }
    [IO.File]::Move($temporary, $destination, $true)
    Write-Output $destination
} finally {
    [IO.File]::Delete($temporary)
    Pop-Location
}
