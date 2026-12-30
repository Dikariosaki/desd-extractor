/*
  DESD Extractor - tablas del NAS (cajas y archivos PDF) en la base de DESD.
  Idempotente: se puede ejecutar varias veces. Los lotes se separan con GO (SSMS / sqlcmd).
  Todas las fechas van en UTC.
*/

IF OBJECT_ID(N'dbo.NAS_BOX', N'U') IS NULL
CREATE TABLE dbo.NAS_BOX (
  NAS_BOX_ID        int IDENTITY(1,1) NOT NULL CONSTRAINT PK_NAS_BOX PRIMARY KEY,
  NAS_ROOT          nvarchar(260) NOT NULL,   -- servidor: \\servidor
  NAS_SHARE         nvarchar(100) NOT NULL,   -- recurso: digitalizacion_g1 ... g4
  BOX_KEY           nvarchar(50)  NOT NULL,   -- nombre normalizado (N2205); coincide con result_file.carpeta
  BOX_NAME          nvarchar(260) NOT NULL,   -- carpeta tal cual esta en disco
  BOX_PATH          nvarchar(450) NOT NULL,   -- ruta completa de la carpeta de la caja
  USER_FOLDER       nvarchar(260) NULL,       -- carpeta de 1.er nivel bajo el recurso (digitalizador)
  BOX_MTIME         datetime2(0)  NULL,       -- fecha de modificacion de la carpeta de la caja
  LAST_FILE_MTIME   datetime2(0)  NULL,       -- la mas reciente entre los PDFs activos
  TOTAL_FILES       int    NOT NULL CONSTRAINT DF_NAS_BOX_TF  DEFAULT 0,  -- PDFs activos
  TOTAL_PAGES       int    NOT NULL CONSTRAINT DF_NAS_BOX_TP  DEFAULT 0,  -- suma de PAGES de PDFs activos
  TOTAL_SIZE_BYTES  bigint NOT NULL CONSTRAINT DF_NAS_BOX_TS  DEFAULT 0,
  ERROR_FILES       int    NOT NULL CONSTRAINT DF_NAS_BOX_EF  DEFAULT 0,  -- PDFs activos sin paginas contadas
  ACTIVO            bit    NOT NULL CONSTRAINT DF_NAS_BOX_ACT DEFAULT 1,
  FIRST_SEEN_AT     datetime2(0) NOT NULL CONSTRAINT DF_NAS_BOX_FS DEFAULT SYSUTCDATETIME(),
  LAST_SEEN_AT      datetime2(0) NOT NULL CONSTRAINT DF_NAS_BOX_LS DEFAULT SYSUTCDATETIME(),
  UPDATED_AT        datetime2(0) NOT NULL CONSTRAINT DF_NAS_BOX_UP DEFAULT SYSUTCDATETIME(),
  CONSTRAINT UQ_NAS_BOX_PATH UNIQUE (BOX_PATH)        -- una fila por carpeta fisica
);
GO

IF NOT EXISTS (SELECT 1 FROM sys.indexes WHERE name = N'IX_NAS_BOX_KEY' AND object_id = OBJECT_ID(N'dbo.NAS_BOX'))
CREATE INDEX IX_NAS_BOX_KEY ON dbo.NAS_BOX (BOX_KEY) INCLUDE (NAS_SHARE, ACTIVO, TOTAL_FILES, TOTAL_PAGES);
GO

IF OBJECT_ID(N'dbo.NAS_FILE', N'U') IS NULL
CREATE TABLE dbo.NAS_FILE (
  NAS_FILE_ID   bigint IDENTITY(1,1) NOT NULL CONSTRAINT PK_NAS_FILE PRIMARY KEY,
  NAS_BOX_ID    int NOT NULL CONSTRAINT FK_NAS_FILE_BOX REFERENCES dbo.NAS_BOX (NAS_BOX_ID),
  FILE_NAME     nvarchar(260) NOT NULL,
  REL_PATH      nvarchar(450) NOT NULL,   -- relativa a la caja (incluye subcarpetas), SIN la extension .pdf
  FILE_PATH     nvarchar(1000) NOT NULL,  -- ruta completa de donde se extrajo
  PAGES         int NULL,                 -- NULL = no se pudo contar
  PAGE_METHOD   varchar(12) NULL,         -- LINEARIZED / TAIL / FULL
  COUNT_ERROR   nvarchar(300) NULL,
  SIZE_BYTES    bigint NOT NULL,
  FILE_MTIME    datetime2(0) NOT NULL,    -- fecha de modificacion del archivo en el NAS
  ACTIVO        bit NOT NULL CONSTRAINT DF_NAS_FILE_ACT DEFAULT 1,
  FIRST_SEEN_AT datetime2(0) NOT NULL CONSTRAINT DF_NAS_FILE_FS DEFAULT SYSUTCDATETIME(),
  UPDATED_AT    datetime2(0) NOT NULL CONSTRAINT DF_NAS_FILE_UP DEFAULT SYSUTCDATETIME(),  -- ultimo cambio
  CONSTRAINT UQ_NAS_FILE UNIQUE (NAS_BOX_ID, REL_PATH)
);
GO

IF NOT EXISTS (SELECT 1 FROM sys.indexes WHERE name = N'IX_NAS_FILE_NAME' AND object_id = OBJECT_ID(N'dbo.NAS_FILE'))
CREATE INDEX IX_NAS_FILE_NAME ON dbo.NAS_FILE (FILE_NAME) INCLUDE (NAS_BOX_ID, PAGES, ACTIVO);
GO

CREATE OR ALTER VIEW dbo.NAS_FILE_V AS
SELECT b.NAS_SHARE, b.BOX_KEY, f.NAS_FILE_ID, f.FILE_NAME,
       f.PAGES AS FILE_PAGES, f.FILE_MTIME,
       b.TOTAL_FILES AS BOX_TOTAL_FILES, b.TOTAL_PAGES AS BOX_TOTAL_PAGES,
       b.BOX_MTIME, b.LAST_FILE_MTIME,
       f.FILE_PATH, b.BOX_PATH, b.USER_FOLDER
FROM dbo.NAS_FILE f
JOIN dbo.NAS_BOX b ON b.NAS_BOX_ID = f.NAS_BOX_ID
WHERE f.ACTIVO = 1 AND b.ACTIVO = 1;
GO

CREATE OR ALTER VIEW dbo.NAS_BOX_RESULT_V AS
SELECT b.NAS_BOX_ID, b.NAS_SHARE, b.BOX_KEY, b.BOX_PATH,
       b.TOTAL_FILES AS NAS_FILES, b.TOTAL_PAGES AS NAS_PAGES, b.BOX_MTIME, b.LAST_FILE_MTIME,
       s.result_id, s.empresa_id, s.status AS DB_STATUS,
       s.total_files AS DB_TOTAL_FILES, s.total_pages AS DB_TOTAL_PAGES,
       s.total_items_expected AS DB_ITEMS_EXPECTED, s.models AS DB_MODELS,
       m.N AS DB_MODELS_COUNT,
       CASE WHEN m.N > 0 THEN CONVERT(bigint, b.TOTAL_PAGES) * m.N END AS NAS_ITEMS_EXPECTED
FROM dbo.NAS_BOX b
JOIN (SELECT DISTINCT f.result_id, f.empresa_id,
             UPPER(LTRIM(RTRIM(CASE WHEN UPPER(LTRIM(f.carpeta)) LIKE N'CAJA %' THEN SUBSTRING(LTRIM(f.carpeta), 6, 50) ELSE f.carpeta END))) AS BOX_KEY
      FROM dbo.result_file f WHERE f.carpeta IS NOT NULL) rf ON rf.BOX_KEY = b.BOX_KEY
JOIN dbo.result_status s ON s.result_id = rf.result_id AND s.empresa_id = rf.empresa_id
JOIN dbo.[result] r ON r.id = s.result_id AND r.empresa_id = s.empresa_id AND r.deleted_at IS NULL
OUTER APPLY (SELECT COUNT(*) AS N
             FROM STRING_SPLIT(REPLACE(REPLACE(COALESCE(s.models, N''), N';', N','), N'|', N','), N',')
             WHERE LTRIM(RTRIM([value])) <> N'') m
WHERE b.ACTIVO = 1;
GO

-- Estado de la subida a Azure Blob (columnas anadidas en la 0.4.0).
IF COL_LENGTH(N'dbo.NAS_FILE', N'BLOB_STATUS') IS NULL
ALTER TABLE dbo.NAS_FILE ADD
  BLOB_PATH        nvarchar(600) NULL,   -- ruta dentro del contenedor
  BLOB_STATUS      varchar(20)   NULL,   -- SUBIDO / YA_ESTABA / DIFERENTE / CAMBIO_DESPUES
  BLOB_UPLOADED_AT datetime2(0)  NULL;
GO
