# Run from any directory. Cargo runs at the repository root to pick up its Windows build config.
$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw 'This development bundle is for Windows x64.' }

$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).ProviderPath
$manifest = Join-Path $PSScriptRoot 'Cargo.toml'
$outputDir = Join-Path $root '.t3'
$destination = Join-Path $outputDir 't3-desktop-native-windows-x64.zip'
$nodeVersion = '26.13.1'
$nodeStem = "node-v$nodeVersion-win-x64"
$nodeZip = Join-Path $outputDir "$nodeStem.zip"
# https://nodejs.org/dist/v26.13.1/SHASUMS256.txt
$buildBin = Join-Path $outputDir "native-node-$nodeVersion"
$buildNode = Join-Path $buildBin 'node.exe'
$nodeExeHash = 'f5109dc868ec38703ad8f305e0aceece717cb60d4889873f434017af4e96cccb'
$stageResult = Join-Path $outputDir ("native-server-path-{0}.txt" -f [guid]::NewGuid())
$priorPath = $env:PATH
$nodeZipHash = 'e2edda75bfb089654705cf65a13b58933bfd5f57148e8ebda916f58a2474f1f7'
$download = "$nodeZip.$([guid]::NewGuid()).tmp"
$sidecarModule = Join-Path $outputDir ("native-sidecar-{0}.mjs" -f [guid]::NewGuid())
$temporary = Join-Path $outputDir ("t3-desktop-native-{0}.zip" -f [guid]::NewGuid())

Push-Location -LiteralPath $root
try {
    [void][IO.Directory]::CreateDirectory($outputDir)
    if (-not (Test-Path -LiteralPath $nodeZip -PathType Leaf)) {
        Invoke-WebRequest -Uri "https://nodejs.org/dist/v$nodeVersion/$nodeStem.zip" -OutFile $download
        if ((Get-FileHash -LiteralPath $download -Algorithm SHA256).Hash -ne $nodeZipHash) {
            throw 'Downloaded Node distribution does not match the official SHA-256.'
        }
        [IO.File]::Move($download,$nodeZip,$true)
    }
    if ((Get-FileHash -LiteralPath $nodeZip -Algorithm SHA256).Hash -ne $nodeZipHash) {
        throw "The cached Node distribution does not match the official SHA-256. Remove $nodeZip and rebuild."
    }
    [void][IO.Directory]::CreateDirectory($buildBin)
    if (-not (Test-Path -LiteralPath $buildNode -PathType Leaf) -or (Get-FileHash -LiteralPath $buildNode).Hash -ne $nodeExeHash) {
        $dist = [IO.Compression.ZipFile]::OpenRead($nodeZip)
        $nodeTemp = Join-Path $buildBin ("node-{0}.tmp" -f [guid]::NewGuid())
        try {
            [IO.Compression.ZipFileExtensions]::ExtractToFile($dist.GetEntry("$nodeStem/node.exe"), $nodeTemp)
            if ((Get-FileHash -LiteralPath $nodeTemp).Hash -ne $nodeExeHash) { throw 'Node executable hash mismatch.' }
            [IO.File]::Move($nodeTemp, $buildNode, $true)
        } finally { $dist.Dispose(); [IO.File]::Delete($nodeTemp) }
    }
    if ((& $buildNode -p "process.version + ' ' + process.arch") -ne "v$nodeVersion x64") { throw 'Unexpected Node runtime.' }
    $serverDist = Join-Path $root 'apps/server/dist'
    foreach ($required in 'bin.mjs','client/index.html','client/third-party-licenses.json') {
        if (-not (Test-Path -LiteralPath (Join-Path $serverDist $required) -PathType Leaf)) {
            throw "Missing server build output $required. Run pnpm run build:desktop first."
        }
    }
    $env:PATH = $buildBin + ';' + (Join-Path $root 'node_modules/.bin') + ';' + $priorPath
    & $buildNode (Join-Path $root 'scripts/stage-desktop-native-server.mjs') $stageResult
    if ($LASTEXITCODE -ne 0) { throw 'Could not stage the Windows server runtime dependencies.' }
    $dependencies = Join-Path ([IO.File]::ReadAllText($stageResult)) 'node_modules'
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

        $nodeDistribution = [IO.Compression.ZipFile]::OpenRead($nodeZip)
        try {
            $files = [ordered]@{
                'node.exe' = 'desktop-runtime/node.exe'
                'LICENSE' = "licenses/node-runtime/$nodeVersion/LICENSE"
            }
            foreach ($item in $files.GetEnumerator()) {
                $source = $nodeDistribution.GetEntry("$nodeStem/$($item.Key)")
                if ($null -eq $source) { throw "Official Node distribution is missing $($item.Key)." }
                $inputStream = $source.Open()
                try {
                    $outputStream = $archive.CreateEntry($item.Value).Open()
                    try { $inputStream.CopyTo($outputStream) } finally { $outputStream.Dispose() }
                } finally { $inputStream.Dispose() }
            }
        } finally { $nodeDistribution.Dispose() }
        Add-File $binary 't3-desktop-native.exe'
        Add-File (Join-Path $root 'LICENSE') 'LICENSE'
        & (Join-Path $root 'scripts/node_modules/.bin/esbuild.cmd') (Join-Path $PSScriptRoot 'backend.mjs') --platform=node --format=esm --bundle --minify --legal-comments=inline "--metafile=$sidecarModule.json" "--outfile=$sidecarModule"
        if ($LASTEXITCODE -ne 0) { throw 'Could not bundle the native client runtime.' }
        $inputs = (Get-Content -Raw -LiteralPath "$sidecarModule.json" | ConvertFrom-Json -AsHashtable).inputs.Keys
        $bundledPackages = foreach ($source in $inputs) {
            if ($source -match '^(.*node_modules/(?:@[^/]+/)?[^/]+)/') { $Matches[1] }
        }
        foreach ($directory in $bundledPackages | Sort-Object -Unique) {
            $package = Get-Content -Raw -LiteralPath (Join-Path $directory 'package.json') | ConvertFrom-Json
            foreach ($notice in Get-Notices $directory) {
                Add-File $notice.FullName "licenses/node/$($package.name)/$($package.version)/$($notice.Name)"
            }
        }
        Add-File $sidecarModule 'desktop-runtime/backend.mjs'
        function Add-Tree($directory, $prefix) {
            foreach ($file in [IO.Directory]::EnumerateFiles($directory, '*', [IO.SearchOption]::AllDirectories)) {
                if ([IO.Path]::GetExtension($file) -eq '.map') { continue }
                $relative = [IO.Path]::GetRelativePath($directory, $file).Replace('\','/')
                Add-File $file "$prefix/$relative"
            }
        }
        Add-File (Join-Path $root 'apps/server/package.json') 'desktop-runtime/server/apps/server/package.json'
        Add-Tree $serverDist 'desktop-runtime/server/apps/server/dist'
        Add-Tree $dependencies 'desktop-runtime/server/node_modules'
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
    $env:PATH = $priorPath
    [IO.File]::Delete($stageResult)
    [IO.File]::Delete($download)
    [IO.File]::Delete("$sidecarModule.json")
    [IO.File]::Delete($sidecarModule)
    [IO.File]::Delete($temporary)
    Pop-Location
}
