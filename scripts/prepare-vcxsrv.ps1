param(
    [switch]$Force
)

$ErrorActionPreference = "Stop"

$PinnedVersion = "21.1.16.1"
$InstallerUrl = "https://github.com/marchaesen/vcxsrv/releases/download/$PinnedVersion/vcxsrv-64.$PinnedVersion.installer.exe"
$ExpectedSha256 = "df7fed8f49665d0592528ab6be9d07111ea73c6848283d128b77690e05b8f90b"

$RepoRoot = Split-Path -Parent $PSScriptRoot
$TargetDir = Join-Path $RepoRoot "src-tauri\resources\vcxsrv"
$VersionFile = Join-Path $TargetDir "vcxsrv-version.txt"
$TargetExe = Join-Path $TargetDir "vcxsrv.exe"

if (-not $Force -and (Test-Path $VersionFile) -and (Test-Path $TargetExe)) {
    $ExistingVersion = (Get-Content -Raw $VersionFile).Trim()
    if ($ExistingVersion -eq $PinnedVersion) {
        Write-Host "VcXsrv $PinnedVersion already prepared at $TargetDir"
        exit 0
    }
}

function Find-7Zip {
    $cmd = Get-Command "7z" -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    foreach ($candidate in @(
        "C:\Program Files\7-Zip\7z.exe",
        "C:\Program Files (x86)\7-Zip\7z.exe"
    )) {
        if (Test-Path $candidate) { return $candidate }
    }
    return $null
}

$SevenZip = Find-7Zip
if (-not $SevenZip) {
    Write-Error @"
未检测到 7-Zip (7z.exe)。
请先安装 7-Zip 后再运行本脚本：
  winget install 7zip.7zip
注：本地开发期如本机已安装 VcXsrv 或已有 X Server 监听端口，可直接运行 npm run tauri dev，无需执行本脚本。
"@
    exit 1
}

$WorkDir = Join-Path ([System.IO.Path]::GetTempPath()) ("glance-vcxsrv-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null

try {
    $InstallerPath = Join-Path $WorkDir "vcxsrv-installer.exe"
    $ExtractDir = Join-Path $WorkDir "extracted"

    Write-Host "Downloading VcXsrv $PinnedVersion..."
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest -Uri $InstallerUrl -OutFile $InstallerPath -UseBasicParsing

    $ActualHash = (Get-FileHash -Path $InstallerPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($ActualHash -ne $ExpectedSha256) {
        throw "SHA256 校验失败！期望: $ExpectedSha256，实际: $ActualHash"
    }
    Write-Host "SHA256 verified: $ActualHash"

    New-Item -ItemType Directory -Force -Path $ExtractDir | Out-Null
    & $SevenZip x $InstallerPath "-o$ExtractDir" -y | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "7z 解压 VcXsrv 安装包失败（退出码: $LASTEXITCODE）"
    }

    if (-not (Test-Path (Join-Path $ExtractDir "vcxsrv.exe"))) {
        throw "解压产物中未找到 vcxsrv.exe"
    }

    if (Test-Path $TargetDir) {
        Get-ChildItem -Path $TargetDir -Force | Where-Object { $_.Name -ne ".gitkeep" } | Remove-Item -Recurse -Force
    } else {
        New-Item -ItemType Directory -Force -Path $TargetDir | Out-Null
    }

    foreach ($exeName in @("vcxsrv.exe", "xkbcomp.exe")) {
        $src = Join-Path $ExtractDir $exeName
        if (Test-Path $src) {
            Copy-Item -Path $src -Destination $TargetDir -Force
        }
    }

    Get-ChildItem -Path $ExtractDir -Filter "*.dll" -File | ForEach-Object {
        Copy-Item -Path $_.FullName -Destination $TargetDir -Force
    }

    foreach ($dirName in @("xkbdata", "fonts", "locale", "etc")) {
        $srcDir = Join-Path $ExtractDir $dirName
        if (Test-Path $srcDir) {
            Copy-Item -Path $srcDir -Destination (Join-Path $TargetDir $dirName) -Recurse -Force
        }
    }

    foreach ($cfgName in @("system.XWinrc", "rgb.txt")) {
        $srcFile = Join-Path $ExtractDir $cfgName
        if (Test-Path $srcFile) {
            Copy-Item -Path $srcFile -Destination $TargetDir -Force
        }
    }

    Set-Content -Path $VersionFile -Value $PinnedVersion -Encoding ASCII -NoNewline
    Write-Host "VcXsrv $PinnedVersion runtime prepared at $TargetDir"
} finally {
    if (Test-Path $WorkDir) {
        Remove-Item -Path $WorkDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
