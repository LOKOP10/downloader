#requires -Version 5.1
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('Standalone', 'Lite', 'Portable')][string]$Variant,
    [Parameter(Mandatory)][string]$BinDir,
    [string]$MediaToolsDir,
    [string]$PythonRuntimeDir
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$target = 'x86_64-pc-windows-msvc'
$repo = Split-Path -Parent $PSScriptRoot
$sidecar = Join-Path $PSScriptRoot 'sidecar'

function Get-InputFile([string]$Path) {
    $file = Get-Item -LiteralPath $Path -Force
    if ($file.PSIsContainer -or ($file.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Expected a regular file: $Path"
    }
    return $file
}

function Get-X64Executable([string]$Path) {
    $file = Get-InputFile $Path
    $stream = [IO.File]::OpenRead($file.FullName)
    try {
        $reader = [IO.BinaryReader]::new($stream)
        if ($stream.Length -lt 64 -or $reader.ReadUInt16() -ne 0x5A4D) { throw "Invalid Windows executable: $Path" }
        $stream.Position = 0x3C
        $stream.Position = $reader.ReadUInt32()
        if ($stream.Length - $stream.Position -lt 6 -or
            $reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) {
            throw "Expected an x64 Windows executable: $Path"
        }
    } finally { $stream.Dispose() }
    return $file
}

function Add-PayloadFile([string]$Source, [string]$Name) {
    $payload.Add($Name, (Get-InputFile $Source).FullName)
}

function Add-PayloadTree([string]$Source, [string]$Prefix) {
    $directory = Get-Item -LiteralPath $Source -Force
    if (!$directory.PSIsContainer -or ($directory.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Expected a regular directory: $Source"
    }
    foreach ($item in Get-ChildItem -LiteralPath $directory.FullName -Force) {
        if ($item.Name -eq '__pycache__' -or $item.Extension -in '.pyc', '.pyo') { continue }
        $name = "$Prefix/$($item.Name)"
        if ($item.PSIsContainer) { Add-PayloadTree $item.FullName $name }
        else { Add-PayloadFile $item.FullName $name }
    }
}

function Get-FileRecord([string]$Path, [string]$Name) {
    $file = Get-InputFile $Path
    return [ordered]@{
        path = $Name
        bytes = $file.Length
        sha256 = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    }
}

Push-Location -LiteralPath $PSScriptRoot
try {
    $metadataJson = & cargo metadata --locked --offline --no-deps --format-version 1 --filter-platform $target
    if ($LASTEXITCODE -ne 0) { throw "cargo metadata failed: $LASTEXITCODE" }
} finally { Pop-Location }
$metadata = ($metadataJson -join "`n") | ConvertFrom-Json
$version = ($metadata.packages | Where-Object name -eq 'vdl-app').version

$sourceCommit = & git -C $repo rev-parse HEAD
if ($LASTEXITCODE -ne 0 -or !($sourceCommit -match '^[0-9a-f]{40}$')) { throw 'Cannot identify the source commit.' }
$sourceChanges = & git -C $repo status --porcelain=v1
if ($LASTEXITCODE -ne 0) { throw 'Cannot identify source changes.' }
if ($version -notmatch '^[0-9]+[.][0-9]+[.][0-9]+$') { throw "Unsupported Windows release version: $version" }

$app = Get-X64Executable (Join-Path $BinDir 'vdl-app.exe')
$pe = $app.VersionInfo
$fileVersion = '{0}.{1}.{2}.{3}' -f $pe.FileMajorPart, $pe.FileMinorPart, $pe.FileBuildPart, $pe.FilePrivatePart
if ($fileVersion -ne "$version.0") { throw "Unexpected vdl-app.exe version: $fileVersion (expected $version.0)" }

# Load the PE as a resource without running its executable code.
if (!('VdlPackaging.Resources' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;

namespace VdlPackaging {
    public static class Resources {
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern IntPtr LoadLibraryEx(string path, IntPtr file, uint flags);
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
        private static extern IntPtr FindResource(IntPtr module, IntPtr name, IntPtr type);
        [DllImport("kernel32.dll")]
        private static extern IntPtr LoadResource(IntPtr module, IntPtr resource);
        [DllImport("kernel32.dll")]
        private static extern IntPtr LockResource(IntPtr resource);
        [DllImport("kernel32.dll")]
        private static extern int SizeofResource(IntPtr module, IntPtr resource);
        [DllImport("kernel32.dll")]
        private static extern bool FreeLibrary(IntPtr module);

        public static byte[] ReadFfmpeg(string path) {
            IntPtr module = LoadLibraryEx(path, IntPtr.Zero, 0x22); // AS_DATAFILE | AS_IMAGE_RESOURCE
            if (module == IntPtr.Zero) throw new Win32Exception(Marshal.GetLastWin32Error());
            try {
                IntPtr resource = FindResource(module, new IntPtr(101), new IntPtr(10)); // RCDATA
                if (resource == IntPtr.Zero) return null;
                int length = SizeofResource(module, resource);
                IntPtr data = LockResource(LoadResource(module, resource));
                if (length <= 0 || data == IntPtr.Zero) throw new InvalidOperationException("Invalid FFmpeg resource");
                byte[] bytes = new byte[length];
                Marshal.Copy(data, bytes, 0, length);
                return bytes;
            } finally { FreeLibrary(module); }
        }
    }
}
'@
}

Add-Type -AssemblyName System.IO.Compression
function Get-ZipEntryRecord($Entry, [string]$Name) {
    $stream = $Entry.Open()
    try {
        return [ordered]@{
            path = $Name
            bytes = $Entry.Length
            sha256 = (Get-FileHash -InputStream $stream -Algorithm SHA256).Hash.ToLowerInvariant()
        }
    } finally { $stream.Dispose() }
}

$embedded = [VdlPackaging.Resources]::ReadFfmpeg($app.FullName)
if (($null -ne $embedded) -ne ($Variant -eq 'Standalone')) {
    throw "Unexpected embedded FFmpeg for $Variant. See docs/windows-release.md for the build command."
}
$embeddedFiles = @()
if ($null -ne $embedded) {
    $resourceStream = [IO.MemoryStream]::new($embedded, $false)
    try {
        $resourceZip = [IO.Compression.ZipArchive]::new($resourceStream)
        try {
            $embeddedFiles = foreach ($name in 'ffmpeg.exe', 'ffprobe.exe') {
                $entry = $resourceZip.GetEntry($name)
                if ($null -eq $entry -or $entry.Length -eq 0) { throw "Embedded media resource is missing $name" }
                Get-ZipEntryRecord $entry "tools/$name"
            }
        } finally { $resourceZip.Dispose() }
    } finally { $resourceStream.Dispose() }
}

$payload = [Collections.Generic.SortedDictionary[string,string]]::new([StringComparer]::Ordinal)
if ($Variant -eq 'Portable') {
    if (!$MediaToolsDir -or !$PythonRuntimeDir) { throw 'Portable requires -MediaToolsDir and -PythonRuntimeDir.' }
    $artifactName = "VideoDownloader-$version-portable.zip"
    Add-PayloadFile $app.FullName 'vdl-app.exe'
    Add-PayloadFile (Get-X64Executable (Join-Path $BinDir 'vdl-cli.exe')).FullName 'vdl-cli.exe'
    foreach ($name in 'ffmpeg.exe', 'ffprobe.exe') {
        Add-PayloadFile (Get-X64Executable (Join-Path $MediaToolsDir $name)).FullName "tools/$name"
    }

    $runtime = Get-Item -LiteralPath $PythonRuntimeDir -Force
    if (!$runtime.PSIsContainer -or ($runtime.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        (Test-Path -LiteralPath (Join-Path $runtime.FullName 'pyvenv.cfg'))) {
        throw 'Use a clean Windows embeddable Python directory.'
    }
    $pythonPrefix = 'sidecar/.venv/Scripts'
    Add-PayloadFile (Get-X64Executable (Join-Path $runtime.FullName 'python.exe')).FullName "$pythonPrefix/python.exe"
    $pthFiles = @(Get-ChildItem -LiteralPath $runtime.FullName -File -Filter 'python*._pth')
    if ($pthFiles.Count -ne 1) { throw 'Expected one pythonXY._pth in the embeddable Python directory.' }
    $pth = Get-InputFile $pthFiles[0].FullName
    $searchPaths = @(Get-Content -LiteralPath $pth.FullName | ForEach-Object { $_.Trim().Replace([char]92, [char]47) } |
        Where-Object { $_ -and !($_.StartsWith('#')) })
    $stdlibZip = $pth.BaseName + '.zip'
    if ($searchPaths.Count -ne 4 -or
        $searchPaths -notcontains $stdlibZip -or $searchPaths -notcontains '.' -or
        $searchPaths -notcontains 'Lib/site-packages' -or $searchPaths -notcontains 'import site') {
        throw "Check $($pth.Name): expected the standard library ZIP, ., Lib/site-packages and import site."
    }
    Add-PayloadFile (Join-Path $runtime.FullName $stdlibZip) "$pythonPrefix/$stdlibZip"
    Add-PayloadFile $pth.FullName "$pythonPrefix/$($pth.Name)"
    $null = Get-InputFile (Join-Path $runtime.FullName ($pth.BaseName + '.dll'))
    foreach ($native in Get-ChildItem -LiteralPath $runtime.FullName -File) {
        if ($native.Extension -in '.dll', '.pyd' -or $native.Name -eq 'LICENSE.txt') {
            Add-PayloadFile $native.FullName "$pythonPrefix/$($native.Name)"
        }
    }

    $sitePackages = Join-Path $runtime.FullName 'Lib/site-packages'
    $requirements = Join-Path $sidecar 'requirements.txt'
    foreach ($requirement in Get-Content -LiteralPath $requirements) {
        if ($requirement -match '^([A-Za-z0-9_-]+)') {
            $package = $Matches[1].Replace('-', '_')
            if (!(Get-ChildItem -LiteralPath $sitePackages -Directory -Filter "$package-*.dist-info")) {
                throw "Missing Sidecar Python dependency: $package"
            }
        }
    }
    Add-PayloadTree $sitePackages "$pythonPrefix/Lib/site-packages"
    $node = Get-X64Executable (Join-Path $sitePackages 'playwright/driver/node.exe')
    if ($node.VersionInfo.FileMajorPart -lt 20) { throw 'Playwright must ship Node.js 20 or newer.' }
    $null = Get-InputFile (Join-Path $sitePackages 'playwright/driver/package/cli.js')

    # Include tracked Sidecar application files, excluding developer profiles and environments.
    $tracked = & git -C $PSScriptRoot -c core.quotepath=false ls-files -- sidecar/app
    if ($LASTEXITCODE -ne 0 -or !$tracked) { throw 'Cannot enumerate Sidecar application files.' }
    foreach ($source in $tracked) { Add-PayloadFile (Join-Path $PSScriptRoot $source) $source }
    if (!$payload.ContainsKey('sidecar/app/core/sites.py')) { throw 'Missing the Sidecar entry point.' }
    Add-PayloadFile $requirements 'sidecar/requirements.txt'
    Add-PayloadFile (Join-Path $repo 'LICENSE') 'LICENSE'
    Add-PayloadFile (Join-Path $repo 'docs/windows-release.md') 'README.md'
} else {
    $suffix = if ($Variant -eq 'Lite') { '-lite' } else { '' }
    $artifactName = "vdl-app-$version-windows-x64$suffix.exe"
}

$outputDir = Join-Path $repo "dist/$version"
$variantName = $Variant.ToLowerInvariant()
$manifestName = "manifest-$variantName.json"
$checksumName = "SHA256SUMS-$variantName.txt"
$outputNames = $artifactName, $manifestName, $checksumName
foreach ($name in $outputNames) {
    if (Test-Path -LiteralPath (Join-Path $outputDir $name)) { throw "Output already exists: $outputDir/$name" }
}

function Write-PortableZip([string]$Destination) {
    $timestamp = [DateTimeOffset]::new(1980, 1, 1, 0, 0, 0, [TimeSpan]::Zero)
    $zipFile = [IO.File]::Open($Destination, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
    try {
        $zip = [IO.Compression.ZipArchive]::new($zipFile, [IO.Compression.ZipArchiveMode]::Create)
        try {
            foreach ($pair in $payload.GetEnumerator()) {
                $entry = $zip.CreateEntry($pair.Key, [IO.Compression.CompressionLevel]::Optimal)
                $entry.LastWriteTime = $timestamp
                $entryStream = $entry.Open()
                try {
                    $inputStream = [IO.File]::OpenRead($pair.Value)
                    try { $inputStream.CopyTo($entryStream) } finally { $inputStream.Dispose() }
                } finally { $entryStream.Dispose() }
            }
        } finally { $zip.Dispose() }
    } finally { $zipFile.Dispose() }
}

$stage = Join-Path ([IO.Path]::GetTempPath()) ('_tmp_vdl_package_' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $stage
$written = [Collections.Generic.List[string]]::new()
function Copy-NewFile([string]$Source, [string]$Destination) {
    $inputStream = [IO.File]::OpenRead($Source)
    try {
        $outputStream = [IO.File]::Open($Destination, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
        try {
            $written.Add($Destination)
            $inputStream.CopyTo($outputStream)
        } finally { $outputStream.Dispose() }
    } finally { $inputStream.Dispose() }
}

try {
    $artifactPath = Join-Path $stage $artifactName
    if ($Variant -eq 'Portable') {
        Write-PortableZip $artifactPath
    } else {
        [IO.File]::Copy($app.FullName, $artifactPath)
    }
    $artifact = Get-FileRecord $artifactPath $artifactName
    $components = if ($Variant -eq 'Portable') {
        $stream = [IO.File]::OpenRead($artifactPath)
        try {
            $archive = [IO.Compression.ZipArchive]::new($stream)
            try {
                foreach ($entry in $archive.Entries) { Get-ZipEntryRecord $entry $entry.FullName }
            } finally { $archive.Dispose() }
        } finally { $stream.Dispose() }
    } else { $artifact }
    $manifestPath = Join-Path $stage $manifestName
    $manifestData = [ordered]@{
        version = $version
        target = $target
        source_commit = $sourceCommit
        source_dirty = [bool]$sourceChanges
        variant = $variantName
        cargo_lock_sha256 = (Get-FileRecord (Join-Path $PSScriptRoot 'Cargo.lock') 'Cargo.lock').sha256
        artifact = $artifact
        components = @($components)
        embedded_media_tools = @($embeddedFiles)
    }
    [IO.File]::WriteAllText($manifestPath, ($manifestData | ConvertTo-Json -Depth 5), [Text.UTF8Encoding]::new($false))
    $manifest = Get-FileRecord $manifestPath $manifestName
    $artifact, $manifest | ForEach-Object {
        '{0}  {1}' -f $_.sha256, $_.path
    } | Set-Content -LiteralPath (Join-Path $stage $checksumName) -Encoding ASCII

    $null = [IO.Directory]::CreateDirectory($outputDir)
    foreach ($name in $outputNames) {
        Copy-NewFile (Join-Path $stage $name) (Join-Path $outputDir $name)
    }
    Write-Output $outputDir
} catch {
    foreach ($path in $written) { Remove-Item -LiteralPath $path -ErrorAction Continue }
    throw
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force
}
