# DESD Extractor

Herramienta en Rust (Windows) que recorre carpetas compartidas de red, cuenta los PDFs y las páginas de cada
caja, detecta todo lo que se sale de la estructura esperada y mantiene al día unas tablas en SQL Server mediante
un agente (servicio de Windows).

Estructura esperada: `\\servidor\recurso\USUARIO\PGNDDHH\CAJA\*.pdf`, con cajas como `N2205`.

## Qué incluye

| Programa | Qué hace |
|---|---|
| `DESD-Extractor.exe` | Interfaz gráfica: configuración, escaneo, traza, anomalías, revisión/aplicación y estado del agente. |
| `desd-extractor-cli.exe` | Lo mismo sin interfaz: `scan`, `boxes`, `anomalies`, `update`. |
| `desd-agent.exe` | Agente residente (servicio `DESDExtractorAgent`): cada N minutos escanea todos los recursos a la vez y sube solo las diferencias a `NAS_BOX` / `NAS_FILE`. |

- **Rápido sobre SMB:** recorrido paralelo de varios recursos con un único pool de hilos, conteo de páginas leyendo
  solo lo necesario de cada PDF y caché `(ruta, tamaño, fecha)` en SQLite.
- **Anomalías:** carpetas mal nombradas (con el nombre probable), vacías, niveles de más, PDFs sueltos, cajas
  duplicadas, PDFs ilegibles… con historial de «resuelta». Solo lectura: nunca se renombra ni se mueve nada.
- **Seguridad:** las claves de SQL no se guardan en archivos (el agente usa el Administrador de credenciales de
  Windows). Escribir en `result_status` exige acción explícita y confirmación escrita; el agente nunca lo hace.
- **Actualizaciones:** la app y el agente detectan versiones nuevas en los *releases* de este repositorio, verifican
  su firma (ed25519) y se reemplazan solos.

Ver [`packaging/LEEME.txt`](packaging/LEEME.txt) para el uso completo y [`packaging/config.ejemplo.toml`](packaging/config.ejemplo.toml)
para la configuración.

## Subida a Azure Blob

El agente puede subir a un contenedor de Azure los PDF cuya caja esté en la tabla `planimetria`, como `<carpeta>/<caja PYS a 6 dígitos>/<nombre>.pdf`.

1. **Agente** → *Tablas y servicio* → *Crear tablas NAS* (añade las columnas `BLOB_*`). El usuario SQL del agente necesita `SELECT` en `planimetria` y `empresa`.
2. **Subir a Azure** → *¿A dónde se suben?*: pega la cadena de conexión o la URL SAS (queda en el Administrador de credenciales de Windows; mejor un SAS con permisos leer, crear y listar), pulsa *Guardar y probar* y elige la empresa.
3. *¿Qué cajas se suben?*: marca las cajas PYS (una a una, con Shift o por rango desde–hasta) y pulsa *Revisar y guardar*. Solo sube lo marcado; las cajas nuevas solo si activas *Incluir las cajas nuevas*.
4. Enciende el interruptor (subida **automática**): primero se muestra un simulacro de lo que se subiría y lo que se retiene. El avance y lo que falta por revisar están en *¿Cómo va?*.

Si no quieres la automática, en el paso 2 elige **Manual**, marca un rango de cajas PYS (o usa *Pegar lista de cajas* con la columna copiada de Excel) y pulsa *Subir ahora*: se suben una sola vez.

Si borras algo en Azure, la aplicación no se entera sola: *¿Cómo va?* → *Volver a comprobar en Azure* lo deja pendiente y corrige las columnas `BLOB_*`.

La aplicación tiene tema claro y oscuro (abajo, en el menú lateral).

Nunca se sobrescribe un blob existente. Las cajas duplicadas solo suben si activas *Subir cajas duplicadas*, y entonces la copia con más PDF. Se retienen los PDF ilegibles o incompletos, en subcarpetas, modificados hace poco o sin número PYS válido.

## Compilar

Requiere Rust estable (edición 2024) y el toolchain MSVC en Windows.

```powershell
cargo test --workspace
.\scripts\package.ps1          # compila en release y arma dist\DESD-Extractor-win64-vX.Y.Z.zip
```

## Publicar una versión

```powershell
.\scripts\release.ps1 -Version 0.3.0
```

Sube la versión en `Cargo.toml`, crea la etiqueta `v0.3.0` y la empuja. GitHub Actions (`release.yml`) ejecuta los
tests, compila, empaqueta, **firma** el zip con la clave del secreto `UPDATE_SIGNING_KEY` y crea el release con
`DESD-Extractor-win64-vX.Y.Z.zip` y `.zip.sig`. Los programas instalados lo detectan y se actualizan.

La clave pública de verificación está en `crates/core/src/update_key.rs`; la privada nunca se guarda en el repositorio.
`release-tool keygen` genera un par nuevo (rotar la clave exige publicar una versión firmada con la clave anterior
que ya lleve la pública nueva).

## Estructura del repositorio

```
crates/core          biblioteca: escáner, PDF, SQLite, SQL Server, anomalías, actualizador
crates/gui           interfaz (egui)
crates/cli           línea de comandos
crates/agent         agente / servicio de Windows
crates/release-tool  generación de claves y firma de paquetes (no se distribuye)
packaging/           archivos que acompañan al paquete (LEEME, ejemplo de config, instalador del servicio)
scripts/             empaquetado y publicación
```

## Licencia

Sin licencia: todos los derechos reservados.
