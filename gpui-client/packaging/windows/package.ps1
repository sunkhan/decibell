<#
.SYNOPSIS
  The Windows installer of the GPUI client (gpui-client/PACKAGING.md, "Windows"): stages decibell.exe,
  every DLL it needs (packaging/windows/dlls.py walks the imports through vcpkg's install tree and the
  Visual C++ runtime), resources\install.json (kind nsis) and the baked resources, the licences; then
  packs Decibell-<v>-x64-setup.exe using the native Direct2D installer (`decibell-installer`).

.EXAMPLE
  packaging\windows\package.ps1 -Binary target\release\decibell.exe -Out target\packages [-Resources target\resources]
  (from gpui-client\, with VCPKG_ROOT set)
#>
param(
  [Parameter(Mandatory)] [string] $Binary,
  [Parameter(Mandatory)] [string] $Out,
  [string] $Resources = "",
  [string] $Vcpkg = $env:VCPKG_ROOT,
  [string] $SetupStub = "",
  [string] $PackTool = ""
)
$ErrorActionPreference = 'Stop'
$client = (Resolve-Path "$PSScriptRoot\..\..").Path
$version = (Get-Content "$client\VERSION" -Raw).Trim()
New-Item -ItemType Directory -Force -Path $Out | Out-Null
$Out = (Resolve-Path $Out).Path
$stage = Join-Path $Out "stage"
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force -Path "$stage\resources", "$stage\licenses" | Out-Null

Copy-Item $Binary "$stage\decibell.exe"

[IO.File]::WriteAllText("$stage\resources\install.json", "{`"kind`":`"nsis`",`"version`":`"$version`"}`n")
foreach ($f in @('gifs.json')) {
  if ($Resources -and (Test-Path "$Resources\$f")) { Copy-Item "$Resources\$f" "$stage\resources\$f" }
}

# The Visual C++ runtime, app-local, from this machine's Visual Studio (vswhere).
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$redist = $null
if (Test-Path $vswhere) {
  $vs = & $vswhere -latest -products * -property installationPath
  $redist = Get-ChildItem "$vs\VC\Redist\MSVC\*\x64\Microsoft.VC14*.CRT" -Directory -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending | Select-Object -First 1
}
$dllArgs = @('--exe', "$stage\decibell.exe", '--search', "$Vcpkg\installed\x64-windows\bin",
             '--system', "$env:SystemRoot\System32", '--copy-to', $stage, '--list', "$Out\dlls.txt")
if ($redist) { $dllArgs += @('--redist', $redist.FullName) }
& python -I "$client\packaging\windows\dlls.py" @dllArgs
if ($LASTEXITCODE -ne 0) { throw "dlls.py failed" }

# The binary is a ship build of this version: the shared check, run by Git for Windows' bash by its
# path (a bare `bash` on a hosted runner can be WSL's launcher, with no distribution behind it), once
# the DLLs are beside it (its `--version` run loads every one the executable imports).
$gitBash = Join-Path $env:ProgramFiles 'Git\bin\bash.exe'
if (-not (Test-Path $gitBash)) {
  $git = (Get-Command git -ErrorAction Stop).Source
  $gitBash = Join-Path (Split-Path (Split-Path $git)) 'bin\bash.exe'
}
if (-not (Test-Path $gitBash)) { throw "Git for Windows' bash.exe not found (looked at $gitBash)" }
# Forward slashes: Git for Windows' bash and coreutils take D:/a/... as they are.
& $gitBash ("$client/packaging/check-ship.sh" -replace '\\', '/') ("$stage/decibell.exe" -replace '\\', '/') $version
if ($LASTEXITCODE -ne 0) { throw "check-ship refused $stage\decibell.exe (its reason is printed above)" }

& python -I "$client\packaging\licenses.py" --target x86_64-pc-windows-msvc --vcpkg "$Vcpkg\installed\x64-windows" `
  --version $version --out "$stage\licenses\THIRD_PARTY_LICENSES.md"
if ($LASTEXITCODE -ne 0) { throw "licenses.py failed" }

# Build the self-contained native installer stub (statically linked CRT -> zero VC++ redist dependency)
# and the payload packer if prebuilt paths weren't provided.
if (-not $SetupStub) {
  $prevRustFlags = $env:RUSTFLAGS
  $env:RUSTFLAGS = "-C target-feature=+crt-static"
  try {
    & cargo build --locked --release --manifest-path "$client\Cargo.toml" `
      --target-dir "$client\target\installer-stub" -p decibell-installer --bin decibell-setup
    if ($LASTEXITCODE -ne 0) { throw "cargo build decibell-setup failed" }
  } finally {
    $env:RUSTFLAGS = $prevRustFlags
  }
  $SetupStub = "$client\target\installer-stub\release\decibell-setup.exe"
}
if (-not $PackTool) {
  & cargo build --locked --release --manifest-path "$client\Cargo.toml" -p decibell-installer --bin decibell-pack
  if ($LASTEXITCODE -ne 0) { throw "cargo build decibell-pack failed" }
  $PackTool = "$client\target\release\decibell-pack.exe"
}

$setup = Join-Path $Out "Decibell-$version-x64-setup.exe"
& $PackTool --stub $SetupStub --stage $stage --version $version --out $setup
if ($LASTEXITCODE -ne 0) { throw "decibell-pack failed" }

# Two tables, each formatted on its own: piped to the default formatter together, the second list took
# the first one's columns (Name, Length) and printed its file names blank (the fourth dry run's log).
Get-Item $setup | Select-Object Name, Length | Format-Table -AutoSize | Out-String -Width 300
Get-ChildItem $stage -Recurse -File | Sort-Object Length -Descending |
  Select-Object @{n='File';e={$_.FullName.Substring($stage.Length + 1)}}, Length | Format-Table -AutoSize | Out-String -Width 300
