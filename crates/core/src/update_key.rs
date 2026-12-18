//! Clave pública con la que se verifican las actualizaciones (la privada nunca está en el repositorio).
//! La genera `release-tool keygen`; solo se cambia si se rota la clave de firma.

pub const PUBLIC_KEY: [u8; 32] = [70, 114, 23, 86, 109, 232, 191, 167, 206, 150, 17, 89, 102, 66, 253, 139, 21, 7, 241, 173, 162, 50, 156, 240, 253, 25, 22, 55, 111, 138, 224, 56];
