<#
  Publica una version nueva: sube la version en Cargo.toml, hace commit, crea la etiqueta vX.Y.Z y la empuja.
  GitHub Actions (release.yml) compila, prueba, firma y crea el release. Las aplicaciones instaladas lo detectan solas.

  Uso:  .\scripts\release.ps1 -Version 0.3.0
#>
param([Parameter(Mandatory)][string]$Version)
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path -Parent $PSScriptRoot)

if ($Version -notmatch '^\d+\.\d+\.\d+$') { throw 'La version debe ser X.Y.Z' }
if (git status --porcelain) { throw 'Hay cambios sin confirmar: haz commit antes de publicar.' }
$branch = git rev-parse --abbrev-ref HEAD
if ($branch -ne 'main') { throw "Publica desde main (estas en $branch)." }
if (git tag --list "v$Version") { throw "La etiqueta v$Version ya existe." }

(Get-Content Cargo.toml -Raw) -replace '(?m)^version = "[^"]+"', "version = `"$Version`"" | Set-Content Cargo.toml -NoNewline -Encoding utf8
cargo check --workspace
if ($LASTEXITCODE -ne 0) { throw 'cargo check fallo' }
git add Cargo.toml Cargo.lock
git commit -m "Version $Version"
git tag "v$Version"
Write-Host "Se va a subir main y la etiqueta v$Version a GitHub (dispara la publicacion)."
git push origin main "v$Version"
