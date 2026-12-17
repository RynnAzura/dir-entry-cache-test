# Registro de cambios (Changelog) — AzuraMedia Native

Este documento registra todas las versiones generadas de **AzuraMedia Native**, qué incluye cada una y qué cambió respecto a la versión anterior.

El formato sigue el estándar [Keep a Changelog](https://keepachangelog.com/es-ES/1.1.0/) y versionado semántico (`MAYOR.MENOR.PARCHE`):

* **MAYOR (`1.0.0`):** Cambios grandes o primera versión pública estable.
* **MENOR (`0.2.0`):** Nuevas funciones compatibles con versiones anteriores.
* **PARCHE (`0.1.2`):** Corrección de bugs, pulido visual o mejoras internas de rendimiento.

---
## [Por lanzar]

---

## [0.1.2] — 2026-12-16

Mejoras de fiabilidad en la carga de miniaturas para recuperar automáticamente las que podían quedar vacías, además de ajustes de memoria y robustez del procesamiento en segundo plano.

### Añadido

* **Reconciliación automática de miniaturas:** cada 1.2 segundos, mientras la galería está en reposo, revalida las filas visibles y cercanas y vuelve a reclamar solicitudes huérfanas. La carga permanece limitada al viewport y su overscan; no precarga toda la biblioteca.

### Corregido

* **Miniaturas que quedaban sin cargar:** las solicitudes visibles que se pierden o quedan huérfanas se detectan y reintentan sin duplicar operaciones activas ni resultados pendientes.
* **Resultados fuera del viewport:** los resultados válidos se conservan en caché aunque la fila haya salido de pantalla, para mostrarse al volver a ella.
* **Robustez de los workers:** se garantiza la finalización de callbacks al descartar trabajos y el pool continúa trabajando tras un pánico aislado.

### Mejorado

* **Aceleración JPEG TurboJPEG en el instalador Windows:** el binario distribuido se compiló con `--features turbojpeg`, habilitando el backend SIMD de `libjpeg-turbo` y su IDCT escalado.
* **Memoria y caché:** se reduce el uso transitorio de memoria al procesar PNGs en escala de grises y se sincroniza la limpieza de caché con escrituras concurrentes.
* **Despacho de overscan:** evita perder trabajo de precarga si aparece una solicitud visible durante la planificación, preservando la prioridad de las filas visibles.

### Requisitos de esta versión

* **SO:** Windows 10/11 de 64 bits.
* **GPU:** Compatible con OpenGL 3.3 Core / OpenGL ES 3.0 (ANGLE).
* **Opcional:** `ffmpeg` en el `PATH` del sistema para miniaturas de videos que no estén en la caché de Windows.

## [0.1.1] — 2026-12-14

Migración completa del backend gráfico a OpenGL con reproducción de video *zero-copy* en GPU, rediseño visual obsidiana y unificación tipográfica en toda la interfaz.

### Añadido

* **Reproducción de video 100 % GPU (*zero-copy*) en OpenGL:** `libmpv` ahora renderiza directo a FBOs OpenGL compartidos con Slint (`hwdec=auto-safe`), eliminando las copias a RAM y la conversión de color en CPU.
* **Tipografía embebida Inter y Geist Mono:** Fuente principal **Inter** con escala tipográfica centralizada (`14 px` base) aplicada en toda la aplicación (barra lateral, barra superior, galería, tarjetas, visor, HUD de video y modales) y **Geist Mono** para relojes de video, contadores, zoom y metadatos técnicos.
* **Transición *fade-in* en miniaturas y portadas:** Aparición suave (`120–130 ms`) al cargar cada imagen en la galería y en el selector de portada.

### Cambiado

* **Backend gráfico migrado de WGPU 30 (DX12) a OpenGL (`renderer-femtovg` + `glow`):** Unifica UI, visor de imágenes/GIFs (shaders GLSL + mipmaps por hardware con `glGenerateMipmap`) y reproductor de video en un solo contexto gráfico, reduciendo drásticamente el consumo de CPU en equipos de gama baja.
* **Rediseño visual negro profundo (obsidiana):** Paleta oscura profunda (`#050506` / `#0c0c0e` / `#000000`) con bordes interiores sutiles de `1 px`, `Sidebar` y `TopBar` flotantes, buscador en cápsula, tarjetas minimalistas sin marcos en reposo y visor de video en píldora flotante.
* **Modales y menús unificados:** Ajuste visual y tipográfico de `SettingsModal`, `CoverPickerModal`, renombrado, confirmación y menús contextuales.

### Corregido

* **Rendimiento de video en equipos con CPU modesto:** Eliminado el cuello de botella de escalado y conversión YUV → RGBA por software, evitando tirones y sobreescalado innecesario en videos 720p/1080p y verticales.

### Requisitos de esta versión

* **SO:** Windows 10/11 de 64 bits.
* **GPU:** Compatible con OpenGL 3.3 Core / OpenGL ES 3.0 (ANGLE).
* **Opcional:** `ffmpeg` en el `PATH` del sistema para miniaturas de videos que no estén en la caché de Windows.
