<#
  Arma dist\DESD-Extractor-win64-vX.Y.Z.zip con los ejecutables en release y los archivos de packaging\.
  La version sale de [workspace.package] en Cargo.toml. No firma: eso lo hace release-tool (ver release.yml).

  Uso:  .\scripts\package.ps1            (compila en release y empaqueta)
        .\scripts\package.ps1 -NoBuild   (empaqueta lo ya compilado)
#>
param([switch]$NoBuild)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$ver = (Select-String -Path 'Cargo.toml' -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
if (-not $ver) { throw 'No encuentro la version en Cargo.toml' }

if (-not $NoBuild) {
    cargo build --release -p desd-extractor -p desd-extractor-cli -p desd-agent -p release-tool
    if ($LASTEXITCODE -ne 0) { throw 'Fallo la compilacion' }
}

$stage = Join-Path $root 'dist\DESD-Extractor'
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force -Path $stage | Out-Null

Copy-Item 'target\release\desd-extractor.exe'     (Join-Path $stage 'DESD-Extractor.exe')
Copy-Item 'target\release\desd-extractor-cli.exe' $stage
Copy-Item 'target\release\desd-agent.exe'         $stage
Copy-Item 'packaging\*' $stage
Copy-Item 'crates\core\sql\nas_schema.sql' $stage
Copy-Item 'crates\core\sql\nas_grants.sql' $stage
Set-Content -Path (Join-Path $stage 'VERSION.txt') -Value $ver -NoNewline -Encoding ascii

$zip = Join-Path $root "dist\DESD-Extractor-win64-v$ver.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path $stage -DestinationPath $zip
Write-Host "Paquete: $zip ($([math]::Round((Get-Item $zip).Length / 1MB, 1)) MB)"
