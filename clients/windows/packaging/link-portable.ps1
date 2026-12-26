# Called from build-msi.ps1 with the same static CRT and path-remapping flags.
$ErrorActionPreference = 'Stop'
$Rc = Get-ChildItem -Path "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\rc.exe" |
    Sort-Object -Property FullName -Descending | Select-Object -First 1
if (-not $Rc) { throw 'Install the x64 Windows SDK to embed the application icon.' }
Push-Location -LiteralPath $PSScriptRoot
try {
  $Resource = Join-Path $PSScriptRoot 'out\freefall.res'
  & $Rc.FullName /nologo /fo $Resource 'Freefall.rc'
  if ($LASTEXITCODE -ne 0) { throw 'Resource compilation failed' }
  cargo rustc --locked --release --manifest-path ..\..\Cargo.toml -p freefall-windows --bin freefall-gui -- -C "link-arg=$Resource"
  if ($LASTEXITCODE -ne 0) { throw 'Portable GUI link failed' }
} finally {
  Pop-Location
}
