/*
  DESD Extractor - permisos del usuario que usa el agente (el usuario SQL del agente; editar el nombre).
  OPCIONAL: solo hace falta si ese usuario aun no puede leer/escribir en las tablas NAS.
  Ejecutar como DBA, DESPUES de nas_schema.sql, en la base de DESD (p. ej. Desd_app).
  Da solo SELECT/INSERT/UPDATE sobre NAS_BOX / NAS_FILE y SELECT sobre las vistas.
  El agente nunca escribe en result_status ni crea objetos (el DDL lo hace nas_schema.sql, una vez).
*/

GRANT SELECT, INSERT, UPDATE ON dbo.NAS_BOX  TO [USUARIO_AGENTE];
GRANT SELECT, INSERT, UPDATE ON dbo.NAS_FILE TO [USUARIO_AGENTE];
GRANT SELECT ON dbo.NAS_FILE_V       TO [USUARIO_AGENTE];
GRANT SELECT ON dbo.NAS_BOX_RESULT_V TO [USUARIO_AGENTE];
GO

-- Comprobacion (ejecutar logueado como ese usuario): las dos primeras deben ser 1
SELECT
  HAS_PERMS_BY_NAME(N'dbo.NAS_FILE', 'OBJECT', 'UPDATE') AS puede_actualizar_nas_file,
  HAS_PERMS_BY_NAME(N'dbo.NAS_BOX',  'OBJECT', 'INSERT') AS puede_insertar_nas_box;
