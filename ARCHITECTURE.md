# AzuraMedia Native — Documentación Técnica y Mapa de Arquitectura

> **Propósito de este documento:** Servir como fuente de verdad técnica para cualquier ingeniero, IA o agente autónomo que trabaje en este repositorio. Describe la arquitectura completa, responsabilidades por módulo, contratos clave entre subsistemas, flujos de datos críticos, trampas conocidas de plataforma y reglas de compilación/pruebas.
>
> **Última actualización:** 2026-12-14 (v0.1.1 compilada, tras migrar el backend gráfico a OpenGL `renderer-femtovg` + `libmpv` *zero-copy*, completar el rediseño obsidiana con escala tipográfica Inter + Geist Mono en toda la UI y verificar **82/82** tests unitarios).

---

## 1. Resumen del proyecto

**AzuraMedia Native** es un gestor de bibliotecas multimedia, galería de alto rendimiento y visor nativo para escritorio (enfocado principalmente en Windows) desarrollado en **Rust (edición 2024)**.

- **Interfaz:** **Slint 1.19** con backend **OpenGL** (`renderer-femtovg`, compartido con `glow 0.18`).
- **Asignador global:** `mimalloc` (`#[global_allocator]` en `src/main.rs`).
- **Runtime asíncrono:** `tokio` multi-hilo (`rt-multi-thread`, `sync`, `time`).
- **Persistencia e índices:** `rusqlite` 0.32 (`bundled`, `array`) con SQLite en modo **WAL**, FTS5 con tokenizador `trigram` y consultas vectorizadas por `rarray`.
- **Visor de imágenes/GIFs:** pipeline gráfico propio sobre **OpenGL 3.3 Core / OpenGL ES 3.0 (ANGLE)** (`glow`, `glGenerateMipmap` nativo en GPU, zoom/pan/rotación/espejo en shader GLSL con Catmull-Rom de 5 muestras, caché LRU en VRAM + prefetch en RAM).
- **Reproductor de video:** carga dinámica por FFI de **`libmpv-2.dll`** (`lib/libmpv-2.dll`) con renderizado **OpenGL *zero-copy*** (`MPV_RENDER_PARAM_API_TYPE = "opengl"`, `hwdec=auto-safe`, doble FBO *ping-pong* compartido vía `BorrowedOpenGLTextureBuilder`) y controles HUD en Slint.
- **Miniaturas:** motor propio multi-nivel (**L1 / L1.5 / L2 / L3**) con cancelación atómica por viewport, carriles aislados, decodificación SIMD en Rust puro, overscan direccional asimétrico y micro-batching de UI por frame.

---

## 2. Stack, dependencias y requisitos de ejecución

### Dependencias principales (`Cargo.toml`)
- **UI y GPU:** `slint` (`1.19`, `renderer-femtovg`), `glow` (`0.18`), `slint-build` (`1.19`), `raw-window-handle` (`0.6`), `mimalloc` (`0.1`).
- **Concurrencia y BD:** `tokio` (`1`), `rusqlite` (`0.32` con `bundled` + `array`).
- **Sistema de archivos y OS:** `walkdir` (`2`), `notify` (`9.0.0`), `trash` (`5.4.0`), `rfd` (`0.15`), `arboard` (`3`), `windows` (`0.58` en Windows).
- **Decodificación y procesamiento de imagen:**
  - `zune-core` (`0.5`) / `zune-jpeg` (`0.5`) / `zune-png` (`0.5`): decodificación JPEG y PNG (8-bit) SIMD directa a RGBA8 en Rust puro.
  - `jpeg-decoder` (`0.3`, `default-features = false`): escalado IDCT reducido (`1/2–1/8`) para JPEGs > 12 MP y fallbacks CMYK/YCCK.
  - `jpeg-encoder` (`0.6`): codificación JPEG rápida en Rust puro para caché L1.5/L2.
  - `fast_image_resize` (`5`): redimensionado SIMD bilinear/convolución en hilo worker.
  - `image` (`0.25`, `default-features = false`, features `jpeg, png, gif, webp, bmp, tiff, ico`).
  - `resvg` (`0.49`, con `svgz, text, system-fonts, raster-images, gif, image-webp`).
  - `kamadak-exif` (`0.5`), `imagesize` (`0.15`).

### Dependencias externas en tiempo de ejecución
- **`libmpv-2.dll`** (incluida en `lib/libmpv-2.dll` / junto al binario o `PATH`) para reproducción de video en el visor.
- **`ffmpeg`** en el `PATH` del sistema para extracción rápida de fotogramas clave de miniaturas de video (`image2pipe` + raw PAM) y fallback de sondas de video.
- **Windows Shell (`IShellItemImageFactory`)** vía COM STA para formatos propietarios del sistema como **HEIC / HEIF / AVIF**, consulta rápida solo-caché (`SIIGBF_INCACHEONLY`) previa a FFmpeg en videos fríos y fallback extremo de video si falla FFmpeg.

### Rutas de datos en disco (`src/app/helpers.rs`)
- **Windows:** `%LOCALAPPDATA%\AzuraMediaNative\`
- **Otros OS:** `$HOME/.local/share/azuramedia-native/`
- Contenido principal:
  - `azuramedia.db` (bibliotecas, archivos, FTS5, favoritos, portadas, ajustes, árbol `folder_nodes`).
  - `cache/thumbs/thumbs_cache.db` (caché persistente de blobs JPEG de miniaturas en SQLite WAL).

### Comandos de compilación y verificación
```powershell
cargo check --all-targets
cargo test
cargo build --release
```
*(Nota sobre Windows: `build.rs` compila `ui/app.slint` y el perfil `release` usa `lto = "fat"`, `codegen-units = 1`, `opt-level = 3`, `strip = true`.)*

---

## 3. Estructura completa del repositorio

```text
azuramedia-native/
├── build.rs                      # Compila ui/app.slint en build time con slint-build
├── Cargo.toml                    # Manifiesto del binario único y perfiles de compilación
├── Cargo.lock                    # Versiones exactas fijadas
├── lib/
│   └── libmpv-2.dll              # Biblioteca nativa libmpv para Windows
├── ARCHITECTURE.md               # Este documento (fuente de verdad y registro de cambios)
├── ui/                           # Interfaz declarativa Slint
│   ├── fonts/                    # Tipografía estática embebida: Inter (Regular/Medium/SemiBold/Bold) y Geist Mono (Regular/Medium)
│   ├── app.slint                 # Ventana principal AppWindow, propiedades y callbacks globales
│   ├── theme.slint               # Paleta obsidiana, escala tipográfica, tokens visuales y TooltipState
│   ├── types.slint               # Structs compartidos Rust <-> Slint (GalleryRow, TileItem, etc.)
│   ├── icons.slint               # Iconografía SVG embebida
│   ├── components/
│   │   ├── tile_card.slint       # Tarjeta de carpeta/archivo multimedia (sin tarjeta sintética "Volver") con badges y selección
│   │   └── widgets.slint         # Controles reutilizables (botones, tooltips, separadores, DarkScrollBar minimalista)
│   ├── dialogs/
│   │   └── overlays.slint        # Menús contextuales, RenameModal, TrashConfirmModal, CoverPickerModal (Flickable+DarkScrollBar), SettingsModal
│   └── views/
│       ├── sidebar.slint         # Navegación lateral flotante (Flickable+DarkScrollBar), vistas inteligentes y lista de bibliotecas
│       ├── topbar.slint          # Barra superior flotante: breadcrumb, búsqueda FTS en cápsula, orden, densidad/layout y acciones
│       ├── gallery_view.slint    # ListView virtualizado con DarkScrollBar, barra de años Timeline y estado vacío
│       ├── viewer_overlay.slint  # Visor a pantalla completa, paneles laterales (Flickable+DarkScrollBar), zoom/EXIF y tira filmstrip
│       └── video_hud.slint       # HUD inferior en píldora flotante para reproducción de video (seek, volumen, pistas, velocidad)
└── src/
    ├── main.rs                   # Arranque OpenGL (renderer-femtovg), ciclo RenderingNotifier, restauración DPI post-show, Tokio y cierre seguro
    ├── cache.rs                  # LruCache<K, V> genérica (límite por cantidad y peso en bytes + compactación O(N))
    ├── fs_ops.rs                 # Renombrado atómico (MoveFileExW), mover, papelera (trash) y revelar en Explorador
    ├── media_decode.rs           # Utilidades compartidas de formato (SVG, GIF, HEIC/AVIF, RAW), rotación y preview RAW
    ├── metadata.rs               # Lectura bajo demanda de metadatos detallados (EXIF/codec) para panel info del visor
    ├── mpv_player.rs             # Integración FFI libmpv-2.dll + renderizado OpenGL zero-copy (doble FBO) + snapshots atómicos
    ├── path_utils.rs             # Normalización Unicode/verbatim Windows (`\\?\`), comparación y migración de prefijos
    ├── scanner.rs                # Recorrido paralelo de directorios, detección de placeholders nube y fast probe
    ├── video_probe.rs            # Parser ISOBMFF/MP4 nativo (duración, dimensiones, rotación) + fallback ffprobe
    ├── watcher.rs                # File watcher con `notify`, filtrado de ruido/temporales y debounce incremental
    ├── win_shell.rs              # Pool STA dedicado para `IShellItemImageFactory` (HEIC/AVIF/video cache-only y fallback) + cancelación
    ├── app/                      # Capa de aplicación y estado UI (single-thread UI + tareas Tokio)
    │   ├── mod.rs                # AppController, ViewerState, NavState, UiTimers y constantes globales UI
    │   ├── actions.rs            # Mutaciones de archivos/carpetas (mover, renombrar, papelera, portadas, bibliotecas)
    │   ├── callbacks_gallery.rs  # Cableado de callbacks Slint de galería, búsqueda, sidebar, contexto y ajustes
    │   ├── callbacks_viewer.rs   # Cableado de callbacks Slint del visor, GIF, zoom/pan y controles libmpv
    │   ├── gallery.rs            # Ciclo de carga de vistas, sync watcher/bibliotecas, favoritos y `dim_indexer`
    │   ├── grid_model.rs         # VirtualGridModel (`slint::Model`), cinemática de scroll, overscan y micro-batcher UI
    │   ├── helpers.rs            # Conversión a slint::Image, formateadores, dark titlebar, clamp DPI `rcWork` y Borderless Fullscreen Win32
    │   ├── layout.rs             # GridLayoutEngine (Uniform, Justified, Timeline), anclas de scroll y búsqueda binaria
    │   ├── lru.rs                # Cachés UI: `UiThumbLru` (presupuesto VRAM), `PageLru` (20 páginas) y `ExifLru`
    │   ├── selection.rs          # SelectionState con soporte `select_all` en O(1) y rangos
    │   ├── viewer.rs             # Apertura/cierre del visor, carga GPU/GIF/video, Borderless Fullscreen, prefetch y filmstrip
    │   ├── viewer_hud.rs         # Auto-ocultado inteligente del HUD, menú info EXIF, portapapeles y teclado del visor
    │   └── viewer_video.rs       # Sincronización de viewport `mpv`, solicitudes de redraw OpenGL y aplicación de snapshots
    ├── db/                       # Capa SQLite principal (`azuramedia.db`)
    │   ├── mod.rs                # ReadPool (4 conexiones), DbState, ViewMode, ViewQuery, ViewMeta, encode_aspect_x1000
    │   ├── schema.rs             # Migraciones hasta v5, tablas `libraries/media_items/favorites/folder_nodes/settings`, FTS5 trigram
    │   ├── queries.rs            # `query_view_meta`, `query_media_by_rowids` (`rarray`), candidatos de portada, `fetch_unprobed_media`
    │   ├── mutations.rs          # Batch updates de sondas, favoritos, portadas personalizadas, ajustes y migración de rutas
    │   └── sync.rs               # Sincronización completa e incremental con filesystem + reconstrucción de `folder_nodes`
    ├── gpu_viewer/               # Motor gráfico OpenGL (`glow`) para visor de imágenes y GIFs
    │   ├── mod.rs                # `GpuViewerEngine`, caché LRU en VRAM (6 ítems / 260 MB), prefetch RAM (`decoded_cache`) y render en `BeforeRendering`
    │   ├── decode.rs             # Decodificación de alta resolución + `decode_animated_gif_progressive` + portapapeles
    │   ├── pipeline.rs           # `GpuCore`, `GlStateGuard`, borrado diferido `GlTexGuard`, `glGenerateMipmap` y premultiplicación sRGB
    │   └── shaders.rs            # Shaders GLSL duales (`330 core` / `300 es`) con Catmull-Rom, rotación/flip/zoom/pan y tablero alfa
    └── thumbs/                   # Motor de miniaturas de alto rendimiento
        ├── mod.rs                # `ThumbEngine`, `ThumbCancelToken`, `VisibleWorkGuard`, `EncodeQueue`, coordinación L1.5->L2->L3
        ├── scheduler.rs          # `ViewportWindow` atómica, `PriorityWorkerPool` P0/P1 y `ShardedCompressedCache` (L1.5)
        ├── disk_cache.rs         # `DiskThumbCache` SQLite WAL (`thumbs_cache.db`, mmap, `rarray`, purga incremental)
        ├── jpeg_codec.rs         # Módulo encapsulado JPEG en Rust puro (`zune-jpeg`, `jpeg-decoder`, `jpeg-encoder`)
        └── decode.rs             # Pipeline L3 por formato (IFD1 EXIF, `zune-png`, RAW preview, SVG `resvg`, FFmpeg PAM + fallback, Shell)
```

---

## 4. Arquitectura detallada por subsistemas

### 4.1 Ciclo de vida y puente Rust ↔ Slint (`src/main.rs`, `src/app/mod.rs`, `src/app/helpers.rs`)
1. `main()` arranca Slint con el backend **`renderer-femtovg` (OpenGL / ANGLE en Windows)** e inicializa Tokio, `DbState` (`azuramedia.db`), `ThumbEngine` (`cache/thumbs`), `WatcherState`, `GpuViewerEngine` y `MpvPlayer`.
2. Restaura preferencias persistidas en tabla `settings` (`sort_preset`, `thumb_quality` 300–600, `grid_preset`, `grid_layout`, `sidebar_collapsed`, volumen/loop de `mpv`, `viewer_filmstrip_open`, geometría de ventana).
3. Conecta `set_rendering_notifier` de Slint sobre `GraphicsAPI::NativeOpenGL { get_proc_address }` para gestionar todo el ciclo OpenGL en un único contexto compartido:
   - **`RenderingSetup`:** inicializa `GpuViewerEngine::attach_opengl` y `MpvPlayer::attach_opengl`.
   - **`BeforeRendering`:** ejecuta subidas pendientes de imágenes/GIFs, limpia texturas diferidas (`GlTexGuard`), dibuja los FBOs de imagen o video (*zero-copy*) y entrega la textura prestada (`BorrowedOpenGLTextureBuilder`) a `ui.set_viewer_image(...)`.
   - **`AfterRendering`:** invoca `mpv.on_after_rendering()` (`mpv_render_context_report_swap`) si se presentó un cuadro de video.
   - **`RenderingTeardown`:** limpia `viewer_image` y llama `detach_opengl()` en ambos motores mientras el contexto OpenGL sigue activo.
4. Crea `VirtualGridModel` (que implementa `slint::Model<Data = GalleryRow>`), construye `AppController` en `Rc`, registra los callbacks (`callbacks_gallery`, `callbacks_viewer`), ejecuta `ctrl.boot()`, lanza el precargado en background de `libmpv-2.dll` y muestra la ventana (`app.show()`).
5. **Restauración de ventana post-`show()`:** aplica `set_maximized(true)` o restaura tamaño/posición físicos clampeados al área de trabajo real (`clamp_window_rect_to_work_area` sobre `rcWork`) dentro de `invoke_from_event_loop` *después* de `app.show()`, una vez Windows ha resuelto el `scale_factor` DPI real del monitor.
6. Todo estado mutable de UI vive en el hilo principal (`AppController` + `RefCell`). Las operaciones costosas corren en Tokio (`spawn_blocking`) o en los pools nativos de `ThumbEngine`/`win_shell`, volviendo a UI vía `app::run_on_ui` (`slint::invoke_from_event_loop`).
7. Al cerrar la ventana (`on_close_requested`), guarda posición/tamaño únicamente si la ventana no está en fullscreen borderless (`!ui.get_viewer_fullscreen()`), maximizada ni minimizada; limpia `viewer_image` y llama `mpv.hide_and_stop()` sin destruir todavía `mpv_handle` para que `RenderingTeardown` libere `mpv_render_context` y FBOs con OpenGL activo. Al terminar `app.run()`, ejecuta `shutdown()` ordenado de `MpvPlayer`, `ThumbEngine`, `win_shell` y `DbState`.

---

### 4.2 Base de datos e indexado (`src/db/`, `src/scanner.rs`, `src/watcher.rs`, `src/video_probe.rs`)
- **Motor SQLite (`azuramedia.db`, versión de esquema `5`):**
  - Configurado en WAL (`synchronous = NORMAL`), `foreign_keys = ON`, `temp_store = MEMORY`, `cache_size = -32000`, `mmap_size = 268435456`.
  - Concurrencia sin bloqueos de lectura gracias a **`ReadPool`** con **4 conexiones `READ_ONLY`** y 1 conexión escritora exclusiva (`Mutex<Connection>`).
- **Tablas e índices clave (`src/db/schema.rs`):**
  - `libraries`: raíces registradas (`id`, `name`, `path`, `created_at`).
  - `media_items`: inventario completo con dimensiones (`width`, `height`), `duration_ms`, `date_taken`, `year_month`, `mime_type`, `media_type`, `parent_folder`.
  - `media_items_fts`: tabla virtual **FTS5** (`tokenize = 'trigram'`) mantenida automáticamente por triggers (`ai`, `ad`, `au`) para búsqueda instantánea de subcadenas.
  - `folder_nodes`: jerarquía materializada de carpetas con contadores precalculados y ruta de carátula (`cover_path`), reconstruida por biblioteca para navegación rápida en `ViewMode::Folders`.
  - `favorites`, `folder_covers` (portadas personalizadas por usuario) y `settings`.
- **Escaneo y sonda de metadatos:**
  - `scanner.rs` recorre directorios con `walkdir`, omite carpetas ignoradas/ocultas y **placeholders de nube** en Windows (atributos `FILE_ATTRIBUTE_OFFLINE` / `RECALL_ON_DATA_ACCESS` de OneDrive/iCloud) para evitar descargas accidentales en segundo plano.
  - `video_probe.rs` lee dimensiones, rotación y duración de contenedores **ISOBMFF/MP4** de forma nativa en Rust (sin proceso externo) y recurre a `ffprobe` solo cuando el formato lo requiere.
  - **`dim_indexer` (`src/app/gallery.rs`):** tras el arranque o sync, sondea en background archivos pendientes (`fetch_unprobed_media(64)`) usando hasta 4 workers en `spawn_blocking`. Cede de forma cooperativa (`GalleryActivityTracker`) cuando el visor está abierto, hay scroll activo, está dentro de los `400 ms` de enfriamiento o existen miniaturas visibles P0 pendientes, y difiere las recargas visuales (`1500` ítems / recarga final) hasta que la galería esté en reposo.
  - `watcher.rs`: monitorea las raíces con `notify`, descarta extensiones temporales/no-media y realiza debounce (`350 ms` silencio / `2000 ms` máx.) para lanzar sincronizaciones incrementales (`<= 128` rutas) o completas.

---

### 4.3 Modelo virtual de galería, layout y cinemática (`src/app/grid_model.rs`, `layout.rs`, `lru.rs`, `selection.rs`)
- **Virtualización por filas (`GridLayoutEngine`):**
  - Tres modos soportados: **Uniform** (cuadrícula clásica), **Justified** (filas proporcionales usando `aspect_x1000` almacenado en DB) y **Timeline** (agrupado por mes con cabeceras y barra lateral de saltos por año `TimelineYearJump`).
  - Flujo unificado de carpetas y archivos multimedia mediante `RowPlan::TileRow` (sin tarjeta sintética `"← Volver"`, delegando la navegación hacia atrás a `TopBar`, breadcrumbs, estado vacío y atajos `Backspace` / `Alt+←`): las carpetas aparecen primero y las imágenes/videos continúan inmediatamente en los huecos restantes de esa misma fila tanto en modo **Uniform** como en **Justified** (donde las carpetas usan relación base `4:3` / `FOLDER_ASPECT_X1000 = 1333` con anchos almacenados en `folder_tile_widths`).
  - Búsqueda binaria $O(\log R)$ sobre `row_offsets` y `media_row_index` para mapear píxeles de scroll $\leftrightarrow$ fila $\leftrightarrow$ índice multimedia (incluyendo filas mixtas carpetas+media, con aislamiento estricto de selección y navegación vertical por columna visual).
  - Preserva la posición ante cambios de ancho/densidad/recarga mediante `ScrollAnchor` (`Folder` o `Media { index, rowid }`).
- **Scrollbars oscuras y modal de portada (`ui/components/widgets.slint`, `ui/dialogs/overlays.slint`):**
  - Todas las superficies desplazables (`GalleryView`, `SettingsModal`, `CoverPickerModal`, `Sidebar`, paneles de pistas y metadatos en `ViewerOverlay`) desactivan las barras nativas de Slint y usan el componente minimalista interactivo `DarkScrollBar` (sin botones de flecha, thumb 6→8 px en hover/drag, salto por clic en pista y auto-ocultado cuando `content-height <= visible-height`).
  - `CoverPickerModal` usa un `Flickable` real con cuadrícula anclada en `y: 0`, `content-height` calculado exactamente desde filas/celda/gap, carga en lote único (`lookup_or_request_extra_thumbs`) y hasta 60 candidatas (`list_folder_cover_candidates` permite hasta 120).
- **Paginación bidireccional (`PageLru`):**
  - Páginas de **`PAGE_SIZE = 200`** ítems con capacidad de **`MAX_CACHED_PAGES = 20`** páginas (4,000 entradas en RAM).
  - Precarga página adyacente según dirección (`page - 1` al subir, `page + 1` al bajar).
- **Cinemática de scroll y Overscan asimétrico (`ScrollKinematics`):**
  - Calcula velocidad suavizada con EMA adaptativa al `dt` y aplica histéresis de **`DIR_HYSTERESIS_PX = 28.0` px** para evitar falsos cambios de dirección por micro-rebotes.
  - Detecta `fast_scrolling` (> `1800 px/s` o salto `>= 85 %` del viewport, salida < `600 px/s`).
  - **Durante `fast_scrolling`:** la ventana viva de `ViewportWindow` se contrae a `±2` filas (`FAST_ALIVE_ROW_MARGIN`), se invalida todo el overscan P1 (`invalidate_overscan`) y se permiten solo hits de caché (`allow_cold_decode = false`).
  - **En scroll suave / al asentarse:** `compute_overscan_rows` precarga **~1.75 pantallas adelante** (6–20 filas) y **~0.75 pantallas atrás** (3–10 filas), ordenadas anillo por anillo desde el borde visible y estrictamente subordinadas a que `pending_visible_count() == 0`.
- **Micro-batching UI (`ThumbUiBatcher`):**
  - El primer resultado tras inactividad se despacha con latencia `0 ms`; ráfagas posteriores se consolidan en **como máximo 1 flush cada `10 ms`** (`UI_THUMB_BATCH_WINDOW_MS`) con un tope de **`MAX_UI_THUMBS_PER_FRAME = 24`** subidas de textura por tick para evitar picos de frame time en ráfagas de hits L1.5.
  - `flush_completed_thumbs` descarta primero claves de `gen_id` antiguo y fuera de `[alive_lo, alive_hi]` antes de convertir a `slint::Image` o insertar en `UiThumbLru` (máx. 600 ítems / presupuesto escalado 96–224 MB según `thumb_quality`), **prioriza estrictamente el rango visible (`vis_first..=vis_last` y extras) sobre el overscan**, reencola cualquier excedente al frente (`requeue_front`) para el siguiente tick de `10 ms`, aplica actualizaciones por celda en `VecModel` activos y coalesce notificaciones `row_changed` por fila.

---

### 4.4 Pipeline completo de miniaturas (`src/thumbs/`, `src/win_shell.rs`)

```text
VirtualGridModel (Hilo UI)
  │ 1. Consulta L1 (UiThumbLru: slint::Image ya subido)
  ▼ (miss)
ThumbEngine::fetch_batch (dedup in_flight + promoción P1->P0 + VisibleWorkGuard)
  │
  ▼ Carril 1: l2_fast_pool (4 workers, PriorityWorkerPool)
  ├─► 2. Consulta L1.5 (ShardedCompressedCache: 16 shards, 64 MB, Arc<[u8]> JPEG)
  │        └─ hit -> zune-jpeg directo RGBA8 -> callback UI (0 consultas SQLite)
  └─► 3. Misses en L1.5 -> SQLite L2 (DiskThumbCache::get_bytes_batch con rarray)
           ├─ hit -> rellena L1.5 + zune-jpeg directo RGBA8 -> callback UI
           └─ miss (si allow_cold_decode) ─┬─► Carril 2: l3_image_pool (2..6 workers: JPEG/PNG/WebP/GIF/RAW/SVG)
                                           └─► Carril 3: l3_slow_pool (2 workers: Video FFmpeg / HEIC / AVIF)
                                                 │
                                                 ▼ ok -> entrega inmediata a UI -> EncodeQueue (cap 128, yield si hay P0)
                                                                                    │
                                                                                    ▼ 2 hilos BELOW_NORMAL (`jpeg-encoder` Q=78)
                                                                              Inserta Arc<[u8]> en L1.5 + DiskThumbCache::put_blocking
```

Decisiones clave del pipeline:
1. **Cancelación instantánea y prioridad viva (`src/thumbs/scheduler.rs`):**
   - `ViewportWindow` empaqueta rango vivo `[lo, hi]`, `center_row` y `overscan_gen` en atómicos sin locks.
   - `PriorityWorkerPool` escoge siempre `Visible (P0)` antes que `Overscan (P1)`, ordena por distancia mínima al centro del viewport y desempata LIFO (`Reverse(seq)`). Nunca arranca `P1` mientras `pending_visible > 0`.
   - Si un ítem `P1` entra en pantalla mientras está en cola o en vuelo, su token y su lote L2 se promueven atómicamente a `P0` y adquieren `VisibleWorkGuard` sin riesgo de bloqueo ni underflow.
2. **Codec JPEG encapsulado (`src/thumbs/jpeg_codec.rs`):**
   - 100 % Rust puro por defecto, encapsulado para permitir conectar `#[cfg(feature = "turbojpeg")]` (con SIMD) en el futuro sin tocar L2, L3 ni el encoder.
   - **L2 / EXIF:** `zune-jpeg` directo a `ColorSpace::RGBA` sobre un único `SharedPixelBuffer<Rgba8Pixel>`.
   - **L3 híbrido:** lee dimensiones de cabecera (`read_info()`) antes de decodificar; si supera `12 MP` y `long_side > 2 * max_size`, decodifica con `jpeg-decoder` usando escalado IDCT (`1/2–1/8`); si no, decodifica directo con `zune-jpeg` y redimensiona con `fast_image_resize` (SIMD).
3. **Decodificación L3 especializada (`src/thumbs/decode.rs`, `src/media_decode.rs`):**
   - **JPEG:** lee primeros 128 KB una sola vez para extraer orientación EXIF y miniatura embebida **IFD1** si cumple tamaño y relación de aspecto.
   - **PNG:** decodificación SIMD directa a RGBA8 en Rust puro mediante `zune-png` (8-bit, reutilizando la cabecera leída sin doble lectura de disco) seguida de `fast_image_resize`; fallback automático en RAM al crate `image` para PNGs de 16 bits o variantes exóticas.
   - **BMP / GIF / ICO:** omiten por completo el parseo EXIF.
   - **RAW:** selecciona la preview JPEG embebida **más pequeña que cumpla `>= max_size`** (fallback a la mayor disponible).
   - **SVG:** rasterizado directo al tamaño destino con `resvg`/`tiny-skia` y composición alfa sobre `#1d1d22`.
   - **Video (Windows Shell fast-path + FFmpeg):** en Windows consulta primero la caché del Explorador vía `win_shell::generate_thumb_cache_only` (`SIIGBF_INCACHEONLY | SIIGBF_THUMBNAILONLY | SIIGBF_RESIZETOFIT`, timeout acotado de `1200 ms`, validando resolución mínima utilizable `>= (max_size/2).clamp(128, 256)`). Ante miss, ejecuta FFmpeg con `-threads 1 -skip_frame nokey -noaccurate_seek -an -sn -dn` hacia salida raw **PAM RGBA (`image2pipe`)** con espera reactiva ligada a `ViewportWindow` (0 ms de polling al cancelar) y cadena de 3 intentos (`00:00:01` nokey → `00:00:00` nokey → sin `-skip_frame nokey`), dejando `win_shell::generate_thumb` completo únicamente como último fallback.
   - **HEIC / AVIF:** aislados en `l3_slow_pool` llamando a `win_shell.rs` (`want_thumb = true`, evitando decodificaciones redundantes fuera del STA).
4. **SQLite de miniaturas afinado (`src/thumbs/disk_cache.rs`):**
   - 4 lectores `READ_ONLY` round-robin con `PRAGMA mmap_size` (**1 GB** en 64 bits, 128 MB en 32 bits), `temp_store = MEMORY` y `prepare_cached`.
   - Hilo escritor `BELOW_NORMAL` que agrupa `Put` (`<= 64`), `Touch` (con cooldown de 1 h) y `Delete` (`RETURNING size`) en ventanas de `120 ms`.
   - Ruta rápida de inserción con `INSERT OR IGNORE` (0 `SELECT` previos para claves nuevas; solo consulta `SELECT size` + `UPDATE` en sobrescrituras).
   - Purga LRU (`purge_one_chunk`) incremental en tandas acotadas (`<= 256` filas / `<= 8 MB`, cediendo `25 ms` entre tandas) sobre `idx_thumbs_lru_v2` + `PRAGMA incremental_vacuum(32)` + `PRAGMA wal_checkpoint(PASSIVE)`.

---

### 4.5 Visor GPU OpenGL y reproductor de video (`src/gpu_viewer/`, `src/mpv_player.rs`, `src/app/viewer*.rs`)
- **`GpuViewerEngine` (`src/gpu_viewer/`):**
  - Renderiza sobre dos `RenderTarget` FBO offscreen en OpenGL (`RGBA8`) alternados dentro de `BeforeRendering`, generando mipmaps por hardware (`glGenerateMipmap`) al subir texturas y protegiendo el estado de FemtoVG con `GlStateGuard`.
  - Caché LRU en VRAM (`GpuTexCache`: máx. **6 texturas / 260 MB** con borrado diferido seguro `GlTexGuard`) + caché de prefetch en RAM (`decoded_cache`: máx. **4 ítems / 180 MB**) alimentada por hilos Tokio sin invocar jamás OpenGL fuera del hilo gráfico.
  - Soporta zoom fluido animado (`zoom_anim` timer), paneo, rotación EXIF + usuario en GPU, volteo horizontal (`flip_x`), composición alfa sobre tablero sin halos y barra de información lateral (`inset_right`).
  - Para **GIFs animados** (`decode_animated_gif_progressive`), entrega el primer frame de inmediato y decodifica progresivamente los demás ya premultiplicados en sRGB (máx. 300 frames / 160 MB), actualizando la textura *in-place* (`glTexSubImage2D`) en `BeforeRendering`.
- **`MpvPlayer` (`src/mpv_player.rs`, `src/app/viewer_video.rs`, `src/app/viewer_hud.rs`):**
  - Carga `libmpv-2.dll` en runtime de forma segura con `LoadLibraryExW`, configura `hwdec=auto-safe` y enlaza `mpv_render_context` (`MPV_RENDER_PARAM_API_TYPE = "opengl"`) sobre el mismo contexto OpenGL de Slint en `RenderingSetup` / `BeforeRendering`.
  - Renderiza *zero-copy* directo a un doble FBO *ping-pong* en VRAM (`compute_render_dims` hasta `3840×2160` sin sobreescalado ni barras negras, `MPV_RENDER_PARAM_FLIP_Y = 0` + `BorrowedOpenGLTextureOrigin::TopLeft`, `MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME = 0`, aislado con `MpvGlGuard`) y reporta swap en `AfterRendering`.
  - `set_stage_visible` y `on_before_rendering` son 100 % no bloqueantes en el hilo UI (atómicos + `try_lock`), eliminando copias CPU/RAM y reduciendo drásticamente el consumo de CPU en reproducción.
  - Expone controles de reproducción, seek, velocidad, pistas de audio/subtítulos, volumen/mute y bucle.
  - **Pantalla completa sin congelamientos en Windows (`set_borderless_fullscreen`):** en Windows, `toggle_viewer_fullscreen` y `close_viewer` gestionan pantalla completa vía Win32 (`src/app/helpers.rs`) guardando `GWL_STYLE`, `GWL_EXSTYLE` y `WINDOWPLACEMENT`, expandiendo la ventana sobre `rcMonitor` más **1 píxel en un borde sin monitor adyacente** (`compute_borderless_fullscreen_rect`) y restaurando el estado exacto + `apply_dark_titlebar` al salir.
  - **HUD y cursor con auto-ocultado inteligente (estilo Windows Media Player):** la detección de movimiento libre sobre el escenario usa `pointer-event(ev)` con `PointerEventKind.move` y deadzone de `3.5 px` (siempre activo aunque el HUD esté oculto), despertando el HUD con animación `opacity` de `180–200 ms ease-out`. La máquina de estados (`HudAutoHideContext`, `eval_hud_bump`, `eval_hud_timer_fired`) solo oculta HUD y cursor cuando `is_video && !mpv_paused` tras `2.5 s` sin actividad de puntero/teclado, bloqueando el ocultado en pausa, hover sobre controles/barra superior/filmstrip, arrastre de seek/volumen o paneles/menús abiertos, y vinculando `mouse-cursor: none` a `self.has-hover` para no dejar nunca el cursor atrapado al salir del visor.

---

## 5. Pruebas existentes (`82` unit tests)

Todas las pruebas unitarias están integradas junto a sus módulos (`#[cfg(test)] mod tests`) y pasan con `cargo test`:
- **`app/`:** `actions` (mensajes/validación), `helpers` (formateadores, `clamp_rect_keeps_window_inside_work_area`, `borderless_fullscreen_rect_avoids_exact_monitor_match_and_adjacent_screens`), `layout` (uniform/justified con filas mixtas carpetas+media sin tarjeta "Volver", timeline, anclas y no-overflow), `lru` (VRAM/páginas/EXIF), `selection` (`select_all` O(1)/rangos), `grid_model` (cinemática EMA+histéresis, overscan asimétrico, pausa cooperativa de `dim_indexer`, micro-batcher UI con tope de 24/frame + prioridad Visible + diferimiento de excedente, aislamiento de selección y foco vertical en filas mixtas), `viewer_hud` (máquina de estados de auto-ocultado del HUD en pausa/reproducción, hover en controles, arrastre, menús abiertos y despertar por movimiento libre).
- **`cache.rs` / `path_utils.rs` / `fs_ops.rs`:** `LruCache`, normalización de rutas Windows/verbatim, renombrado/movimiento seguro sin colisiones.
- **`db/`:** esquema v5, FTS5 trigram, `rarray`, `folder_nodes`, migraciones y sincronización de huérfanos/offline.
- **`scanner.rs` / `video_probe.rs` / `watcher.rs`:** escaneo, parseo EXIF, probe ISOBMFF/MP4/ffprobe, filtrado de eventos del watcher.
- **`gpu_viewer/` / `mpv_player.rs` / `media_decode.rs` / `win_shell.rs`:** premultiplicación sRGB, encabezados GLSL Desktop/GLES (`glsl_headers_switch_between_desktop_and_gles`), `compute_render_dims` sin sobreescalado ni barras negras, lifecycle `mpv` (`mpv_core_initializes_and_shuts_down_cleanly`), extracción de preview RAW más pequeña válida, swizzle BGRA y flags `SIIGBF_INCACHEONLY` en modo `cache_only`.
- **`thumbs/`:** `jpeg_codec` (roundtrip opaco/transparente + IDCT), `decode` (EXIF IFD1, `zune-png` opaco/alfa + fallback 16-bit, PAM, argumentos FFmpeg + fallback), `disk_cache` (`rarray`, `INSERT OR IGNORE` sin `SELECT`, purga incremental), `scheduler` (`ViewportWindow`, subordinación P1 < P0, `ShardedCompressedCache`), `mod.rs` (dedup `in_flight`, modo solo-caché, yield de `EncodeQueue` para P0, hit L1.5 sin SQLite, balance `pending_visible_count` en promoción P1→P0).

---

## 6. Invariantes, trampas de plataforma y reglas a tener en cuenta

> **Leer antes de modificar ventana, gráficos, Slint, concurrencia o decodificadores.** Cada punto documenta un fallo real ya diagnosticado y resuelto en este proyecto para evitar regresiones silenciosas.

### 6.1 Windows, OpenGL, pantalla completa y drivers híbridos (AMD / NVIDIA / DWM)
- **Contexto OpenGL único (nunca mezclar OpenGL + WGPU DX12 en el mismo proceso):** abrir un contexto WGL OpenGL secundario mientras Slint corre WGPU DX12 provoca un cierre `0xc0000005` en `atio6axx.dll` en GPUs AMD. Toda la app (`FemtoVG`, `GpuViewerEngine` y `libmpv`) debe compartir el único contexto OpenGL/ANGLE de Slint (`renderer-femtovg`).
- **Higiene de estado y afinidad de hilo OpenGL:** jamás invocar OpenGL desde hilos Tokio (decodificar en RAM hacia `decoded_cache` y subir en `BeforeRendering`; diferir `glDeleteTextures` vía `GlTexGuard`). Proteger siempre los pases del visor y de `libmpv` con `GlStateGuard` / `MpvGlGuard` para no corromper la caché de estado interno de FemtoVG.
- **Mipmaps y orientación de FBOs en OpenGL/ANGLE:** usar siempre `glGenerateMipmap(GL_TEXTURE_2D)` nativo (no generar mipmaps manualmente adjuntando niveles al FBO mientras se limita `TEXTURE_MAX_LEVEL`, ya que en ANGLE produce *feedback loop* / FBO incompleto y mipmaps transparentes). Tanto el FBO de `GpuViewerEngine` como el FBO de `libmpv` (con `MPV_RENDER_PARAM_FLIP_Y = 0`) usan `BorrowedOpenGLTextureOrigin::TopLeft`.
- **Cierre ordenado de `libmpv` con OpenGL:** en `on_close_requested`, limpiar `viewer_image` y llamar `mpv.hide_and_stop()` sin destruir todavía `mpv_handle`; dejar que `RenderingTeardown` libere `mpv_render_context` y los FBOs con el contexto GL activo, y ejecutar `mpv.shutdown()` al terminar `app.run()`.
- **No sustituir `set_borderless_fullscreen` por `ui.window().set_fullscreen(true)` en Windows:** cuando una ventana sin bordes coincide exactamente con `rcMonitor` (`100 %` exacto), Windows DWM promueve el swapchain a MPO/Independent Flip y el servicio de drivers `AMD External Events Utility` (confirmado incluso en ramas estables como Adrenalin `26.3.1` y `26.11.2`) congela el cursor de hardware del sistema durante 1–3 segundos. Expandir **+1 px en un borde libre sin monitor adyacente** (`compute_borderless_fullscreen_rect`) evita esa promoción exacta sin artefactos visibles y protege a todos los usuarios sin tocar servicios ni registro de Windows.
- **Restauración y cierre en fullscreen borderless:** al salir de fullscreen borderless, restaurar siempre `GWL_STYLE` (sin `WS_MAXIMIZE` previo para que `SetWindowPlacement` aplique el estado real), `GWL_EXSTYLE`, `WINDOWPLACEMENT` y volver a llamar `apply_dark_titlebar`. En `on_close_requested`, comprobar `!ui.get_viewer_fullscreen()` antes de persistir `window_width/height/x/y` (porque Win32 borderless no marca `win.is_fullscreen() == true`).

### 6.2 Geometría de ventana y escala DPI (Windows 125 % / 150 %)
- **Aplicar geometría y maximizado siempre *después* de `app.show()`:** llamar `set_size` o `set_maximized(true)` antes de que la ventana sea visible en Windows con DPI > 100 % provoca que la ventana arranque maximizada pero encogida (~80 %) y exija 2 clics en Maximizar. Mantener la restauración diferida en `invoke_from_event_loop` tras `app.show()`.
- **Nunca sobrescribir la geometría normal al cerrar maximizado/minimizado:** persistir `window_maximized = true/false`, pero actualizar `window_width/height/x/y` solo en estado normal y clampear siempre al área de trabajo (`rcWork`, no `rcMonitor`) vía `clamp_window_rect_to_work_area` para que la ventana nunca quede cortada detrás de la barra de tareas.

### 6.3 Trampas de Slint UI
- **`TouchArea::moved` solo dispara al arrastrar con clic presionado:** para detectar movimiento libre del ratón (p. ej. despertar el HUD de video o vista previa de seek), usar siempre `pointer-event(ev)` comprobando `ev.kind == PointerEventKind.move` con deadzone (~3.5 px) y mantener activo el `TouchArea` de fondo incluso cuando el HUD tenga `opacity: 0`.
- **Cursor oculto (`mouse-cursor: none`):** vincularlo siempre a `self.has-hover` (y desactivarlo durante pausas, hover en controles, arrastres o transiciones de pantalla completa) para que el cursor jamás quede atrapado/invisible fuera del visor.
- **Scrollbars y modales `Flickable`:** desactivar las scrollbars nativas de Slint (`always-off`) y usar `DarkScrollBar` con margen derecho suficiente para no pisar contenido ni pies de modal. En cuadrículas dentro de `Flickable` (como `CoverPickerModal`), anclar el contenido en `y: 0` con `content-height` exacto y evitar que un `TouchArea` backdrop padre intercepte la rueda del ratón.

### 6.4 Concurrencia, hilo UI y pipeline de miniaturas
- **Cero bloqueos en el hilo UI:**
  - `MpvPlayer::set_stage_visible` y `on_before_rendering` deben permanecer libres de bloqueos (atómicos + `try_lock` + `MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME = 0`); nunca bloquear el hilo gráfico/UI esperando un PTS ni comandos síncronos de `libmpv`.
  - El hilo UI solo puede consultar **L1 (`UiThumbLru`)**; jamás leer L1.5 (`ShardedCompressedCache`) ni SQLite desde el hilo principal.
- **Invariante estricto de `pending_visible_count()`:** toda tarea `Visible (P0)` o promovida `P1 → P0` debe adquirir un `VisibleWorkGuard` RAII ligado a `Drop`. Un desbalance de `+1` dejaría `pending_visible > 0` para siempre, bloqueando indefinidamente el overscan P1 y `dim_indexer`.
- **No bloquear workers L3 en `EncodeQueue`:** cuando `EncodeQueue` se sature mientras los hilos `BELOW_NORMAL` escriben a SQLite, los workers L3 deben ceder (`push_with_p0_yield`) si existen tareas P0 esperando, priorizando siempre el viewport.
- **Tope de subidas de textura por frame:** mantener `MAX_UI_THUMBS_PER_FRAME = 24` en `ThumbUiBatcher` drenando siempre primero el rango visible (`vis_first..=vis_last`) y difiriendo el overscan excedente al siguiente tick de `10 ms`.

### 6.5 Codecs, FFmpeg y compilación en Windows
- **Encapsulación en `src/thumbs/jpeg_codec.rs`:** mantener toda la decodificación/codificación JPEG detrás de este módulo. Conservar `jpeg-decoder` con `default-features = false` (sin `rayon`, para no crear otro pool de hilos). Si algún día se activa una feature opcional `turbojpeg`, exigir siempre `require-simd` y verificar `CMake + NASM` en `PATH` (sin NASM compila un fallback escalar más lento que `zune-jpeg`).
- **Fallback de FFmpeg en videos cortos:** mantener la cadena de 3 intentos (`00:00:01 nokey` → `00:00:00 nokey` → compatible sin `-skip_frame nokey`), ya que videos cortos con un único keyframe en `t=0` devuelven 0 bytes cuando se pide `-ss 00:00:01 -skip_frame nokey`.
- **Archivos en la nube (OneDrive/iCloud):** conservar el filtrado de `FILE_ATTRIBUTE_OFFLINE` / `RECALL_ON_DATA_ACCESS` en `scanner.rs` para no disparar descargas masivas accidentales al indexar o generar miniaturas.

---

## 7. Regla obligatoria de actualización para cualquier IA o agente

> **[OBLIGATORIO PARA CUALQUIER IA, AGENTE O COLABORADOR]**
>
> **Cada vez que realices cualquier modificación en este proyecto** (nueva funcionalidad, corrección de bugs, refactorización, optimización de rendimiento, cambio de esquema en SQLite, nueva dependencia en `Cargo.toml`, cambio en archivos `.slint`, nuevo test o cambio de comportamiento/constantes relevantes), **DEBES actualizar obligatoriamente este archivo (`ARCHITECTURE.md`) en el mismo turno o commit**:
>
> 1. **Actualiza las secciones afectadas** (estructura de carpetas, flujo de arquitectura, parámetros/límites, trampas/invariantes en la sección 6 o pruebas) para que nunca queden desfasadas respecto al código real.
> 2. **Agrega una nueva entrada al principio del Historial de cambios** (sección 8) indicando fecha, resumen técnico preciso, archivos modificados y resultado de `cargo check --all-targets` / `cargo test`.
> 3. **No omitas esta regla bajo ningún concepto:** la documentación desactualizada invalida el contexto de futuros agentes que trabajen en el repositorio.

---

## 8. Historial de cambios (Changelog)

### 2026-12-14 — Escala tipográfica completa (Bloque 2) y compilación `v0.1.1`
- **Unificación tipográfica `14 px` base en galería, visor y modales (`ui/components/tile_card.slint`, `ui/views/gallery_view.slint`, `ui/views/video_hud.slint`, `ui/views/viewer_overlay.slint`, `ui/dialogs/overlays.slint`):** Aplicados los tokens centralizados `Theme.font-2xs`–`Theme.font-xl` al resto de la interfaz (tarjetas, badges, bienvenida/estado vacío, cabeceras Timeline, barra de estado, HUD de video, paneles laterales del visor y modales `SettingsModal`/`CoverPickerModal`/`RenameModal`/`TrashConfirmModal`), ajustando alturas de badges y barras para una lectura uniforme.
- **Actualización de textos de stack y empaquetado (`ui/views/gallery_view.slint`, `ui/dialogs/overlays.slint`, `CHANGELOG.md`):** Actualizadas las referencias visibles de `WGPU 30` a `OpenGL` y compilada la versión **`v0.1.1`** en perfil `release`.
- **Verificación:** `cargo check --all-targets` (0 warnings), `cargo test` (**82/82** tests pasando) y `cargo build --release` exitoso.

### 2026-12-14 — Migración completa a OpenGL (`renderer-femtovg` + `libmpv` *zero-copy*), paleta obsidiana e Inter
- **Migración gráfica de WGPU 30 a OpenGL (`Cargo.toml`, `src/main.rs`, `src/gpu_viewer/*`, `src/mpv_player.rs`, `src/app/viewer*.rs`):** Cambiado el backend de Slint a `renderer-femtovg` + `glow 0.18` para compartir un único contexto OpenGL/ANGLE entre la UI, el visor de imágenes y `libmpv` (eliminando el crash `0xc0000005` de `atio6axx.dll` al mezclar DX12 y OpenGL).
- **Video 100 % GPU *zero-copy* (`src/mpv_player.rs`, `src/app/viewer_video.rs`):** Migrado `libmpv` a `MPV_RENDER_PARAM_API_TYPE = "opengl"` + `hwdec=auto-safe` sobre doble FBO *ping-pong* en `BeforeRendering` / `AfterRendering` (`BorrowedOpenGLTextureOrigin::TopLeft`, `MpvGlGuard`, `compute_render_dims` hasta 4K sin sobreescalado ni barras negras). Reducido drásticamente el uso de CPU en reproducción de video (~15–20 % GPU, cero copias a RAM).
- **Visor de imágenes/GIFs OpenGL (`src/gpu_viewer/shaders.rs`, `pipeline.rs`, `mod.rs`, `src/app/viewer.rs`, `viewer_hud.rs`):** Portado el shader Catmull-Rom/sRGB/alfa a GLSL dual (`330 core` / `300 es`), `glGenerateMipmap` nativo, `GlStateGuard`, borrado diferido `GlTexGuard` y caché de prefetch en RAM (`decoded_cache`) con subida en `BeforeRendering`.
- **Pulido visual adicional (`ui/theme.slint`, `ui/app.slint`, `ui/components/widgets.slint`, `ui/views/sidebar.slint`, `ui/views/topbar.slint`, `ui/views/gallery_view.slint`, `ui/dialogs/overlays.slint`):** Paleta negro profundo obsidiana (`#050506` / `#0c0c0e` / `#000000`), tipografía `Inter` + `Geist Mono`, escala tipográfica centralizada (`font-2xs`–`font-xl`, base `14 px` aplicada en controles, `Sidebar` y `TopBar`), y etiquetas limpias sin óvalos en `S / M / L` y versión.
- **Verificación:** `cargo check --all-targets` (0 warnings) y `cargo test` (**82/82** tests pasando).

### 2026-12-14 — Rediseño visual editorial (1A + 2A + 3A + 4A) y tipografía Geist / Geist Mono
- **Tipografía embebida y tokens editoriales (`ui/fonts/`, `ui/app.slint`, `ui/theme.slint`, `ui/components/widgets.slint`):** Embebidas fuentes estáticas `Geist` (`Regular/Medium/SemiBold`) como `default-font-family` y `Geist Mono` (`Regular/Medium`) para relojes, contadores, zoom, rutas y valores EXIF/técnicos (`MetaRow.mono`, `ViewerToolBtn.mono-label`). Actualizada la paleta `Theme` a oscuro editorial neutro (`#0e0f12` / `#141519` / `#1a1c22`) con bordes interiores de `1 px`, `bg-hud-pill` y `radius-pill`.
- **Navegación flotante con aire (`ui/views/sidebar.slint`, `ui/views/topbar.slint`):** Convertidas `Sidebar` y `TopBar` en paneles flotantes redondeados sobre el lienzo base, con buscador en cápsula, controles de vista/orden/sync agrupados y contadores/versión en `Geist Mono`.
- **Tarjetas limpias y galería (`ui/components/tile_card.slint`, `ui/views/gallery_view.slint`):** Eliminados marcos en reposo en tarjetas multimedia, añadido *fade-in* suave (`130 ms ease-out`) en miniaturas y portadas conservando el aislamiento de `clip: true`, badges en cápsula con `Geist Mono`, barra flotante de selección en píldora y pie de estado discreto.
- **Visor y HUD en píldora flotante (`ui/views/video_hud.slint`, `ui/views/viewer_overlay.slint`):** Rediseñado `VideoHudBar` como píldora flotante centrada sobre degradado inferior con barra de progreso delgada (`3 px → 6 px` en hover), preview/tiempos en `Geist Mono` y controles de imagen/GIF/barra superior en cápsulas, preservando `pointer-event(ev)` (`PointerEventKind.move`, deadzone `3.5 px`) y `mouse-cursor: none` ligado a `self.has-hover`.
- **Modales y menús (`ui/dialogs/overlays.slint`):** Unificada la estética editorial, *fade-in* en `CoverPickerModal` y `Geist Mono` en rutas/estadísticas de `SettingsModal` manteniendo intactos `DarkScrollBar` y los márgenes de scroll.
- **Verificación:** `cargo check --all-targets` (0 warnings) y `cargo test` (**81/81** tests pasando).

### 2026-12-14 — Borderless Fullscreen Win32 (`+1 px`), geometría DPI y sección de invariantes
- **Borderless Fullscreen Win32 resistente a freeze de drivers (`src/app/helpers.rs`, `src/app/viewer.rs`, `src/main.rs`):** Implementados `compute_borderless_fullscreen_rect` y `set_borderless_fullscreen` vía Win32 (`SetWindowLongW`, `SetWindowPlacement`, `SetWindowPos`) expandiendo `+1 px` en un borde sin monitor adyacente para evitar la promoción exacta DXGI/MPO que congelaba el cursor con `AMD External Events Utility` en laptops híbridas. Conectado en `toggle_viewer_fullscreen` y `close_viewer`, restaurando estilo/placement exactos + `apply_dark_titlebar` al salir y protegiendo `on_close_requested` con `!ui.get_viewer_fullscreen()`.
- **Restauración de ventana DPI y clamp al área de trabajo (`src/main.rs`, `src/app/helpers.rs`):** Al cerrar en estado maximizado o pantalla completa ya no se sobrescriben `window_width/height/x/y`; la restauración maximizada se aplica tras `app.show()` en el event loop con el DPI real del monitor, y las ventanas normales se ajustan con `clamp_window_rect_to_work_area` (`rcWork`) para no quedar cortadas tras la barra de tareas. Configurado `WGPUSettings` con `PowerPreference::LowPower`.
- **Transición de pantalla completa no bloqueante en video (`src/mpv_player.rs`, `src/app/viewer.rs`):** `set_stage_visible` y `take_latest_slint_frame_for_gen` operan sin bloquear el hilo UI (atómicos + `try_lock`), `begin_window_transition(120 ms)` pausa brevemente las realocaciones WGPU durante cambios de modo de ventana y `toggle_viewer_fullscreen` mantiene cursor y HUD visibles antes de transicionar.
- **Documentación:** Añadida la Sección 6 (*Invariantes, trampas de plataforma y reglas a tener en cuenta*) en `ARCHITECTURE.md` para preservar las lecciones críticas de Windows/Slint/WGPU/concurrencia.
- **Verificación:** `cargo check --all-targets` (0 warnings) y `cargo test` (**81/81** tests pasando, incluyendo `clamp_rect_keeps_window_inside_work_area` y `borderless_fullscreen_rect_avoids_exact_monitor_match_and_adjacent_screens`).

### 2026-12-14 — Auto-ocultado inteligente del HUD y despertar por movimiento libre en el visor de video
- **Detección real de movimiento libre en Slint (`ui/views/viewer_overlay.slint`, `ui/views/video_hud.slint`, `ui/app.slint`):** Reemplazado `TouchArea::moved` (que solo disparaba al arrastrar) por `pointer-event(ev)` comprobando `PointerEventKind.move` con deadzone de `3.5 px` sobre el escenario completo del visor (siempre activo aunque el HUD esté oculto), barra superior, botones de navegación, `filmstrip` y `VideoHudBar` (incluyendo vista previa de tiempo en hover sobre la barra de seek y seguimiento `mpv-vol-drag-changed` en el slider de volumen).
- **Reglas inteligentes de auto-ocultado (`src/app/viewer_hud.rs`, `src/app/callbacks_viewer.rs`, `src/app/viewer_video.rs`, `src/app/mod.rs`, `src/app/viewer.rs`):** Extraída la máquina de estados `HudAutoHideContext` / `eval_hud_bump` / `eval_hud_timer_fired`: solo oculta HUD y cursor cuando `is_video && is_playing` tras `HUD_HIDE_DELAY_MS` (`2.5 s`) sin actividad; mantiene HUD y cursor siempre visibles en pausa (re-armando el temporizador al reanudar o ante snapshots `mpv`), en imágenes estáticas, al hacer hover sobre controles, arrastrar seek/volumen o tener paneles/menús abiertos; evita falsos resets de `pointer_in_hud_zone` en atajos de teclado o al pasar por botones hijos, y vincula `mouse-cursor: none` a `self.has-hover` para no dejar nunca el cursor atrapado al salir del visor.
- **Transición suave e interacción natural:** Mantenida transición `opacity` de `180–200 ms ease-out` con `visible: self.opacity > 0.01` para deshabilitar botones solo cuando son invisibles sin interferir con clics directos de pausa/reproducción sobre el video.
- **Pruebas y verificación:** Añadidas 3 pruebas unitarias de la máquina de estados en `src/app/viewer_hud.rs`. Verificado `cargo check --all-targets` (0 warnings) y `cargo test` (**79/79** tests pasando).

### 2026-12-14 — Bloque 5.5: micro-optimizaciones finales del pipeline de miniaturas
- **Tope de subidas de textura por frame con prioridad Visible (`src/app/grid_model.rs`):** Añadidos `MAX_UI_THUMBS_PER_FRAME = 24`, `prioritize_and_cap_ui_batch` y `ThumbUiBatcher::requeue_front`. Al drenar cada tick de `10 ms`, descarta entradas obsoletas o fuera de `[alive_lo, alive_hi]` sin gastar presupuesto, prioriza estrictamente miniaturas del rango visible (`vis_first..=vis_last` y extras) frente al overscan y reencola automáticamente cualquier excedente vivo para el siguiente tick sin perder entregas ni emitir `row_changed` redundantes.
- **Fast-path `SIIGBF_INCACHEONLY` en Windows Shell antes de FFmpeg (`src/win_shell.rs`, `src/thumbs/decode.rs`):** Añadidos `build_shell_image_flags(cache_only)` y `win_shell::generate_thumb_cache_only` (`SIIGBF_INCACHEONLY | SIIGBF_THUMBNAILONLY | SIIGBF_RESIZETOFIT`, timeout acotado de `1200 ms`). En videos fríos en Windows, `generate_thumb_rgba_sync` consulta primero la caché del Explorador y retorna de inmediato si el hit tiene resolución utilizable (`>= (max_size/2).clamp(128, 256)`); ante miss, ejecuta la cadena de 3 intentos de FFmpeg y deja `win_shell::generate_thumb` únicamente como fallback final.
- **Decodificación PNG SIMD en Rust puro con `zune-png` (`Cargo.toml`, `src/thumbs/decode.rs`):** Añadida dependencia `zune-png = "0.5"` (compatible con `zune-core = "0.5"`). Implementados `decode_png_bytes_to_rgba_fast` y `generate_png_thumb_rgba` para decodificar PNGs de 8 bits directo a RGBA8 antes de `fast_image_resize` sin doble lectura de disco, con fallback automático en RAM al crate `image` para PNGs de 16 bits o formatos no soportados.
- **Pruebas y verificación:** Añadidos `ui_thumb_batcher_caps_per_frame_prioritizes_visible_and_defers_overflow`, `zune_png_decodes_opaque_and_transparent_and_falls_back_on_16bit` y `shell_image_flags_include_incacheonly_only_in_cache_only_mode`. Verificado `cargo check --all-targets` (0 warnings) y `cargo test` (**76/76** tests pasando).

### 2026-12-13 — Correcciones visuales Slint, flujo unificado carpetas+media y `DarkScrollBar`
- **Eliminación de tarjeta sintética "← Volver":** Retirada la tarjeta `kind == 1` y el parámetro `has_back` de `GridLayoutEngine` (`src/app/layout.rs`), `VirtualGridModel` (`src/app/grid_model.rs`), `src/app/gallery.rs`, `ui/components/tile_card.slint`, `ui/views/gallery_view.slint` y `ui/types.slint`. La navegación hacia atrás se mantiene intacta desde `topbar.slint`, breadcrumbs, botón de estado vacío y atajos `Backspace` / `Alt+←`.
- **Unificación de carpetas y archivos multimedia en el mismo flujo de filas:** Reemplazados `RowPlan::FolderRow` / `RowPlan::MediaRow` por `RowPlan::TileRow` y `push_unified_range` en `src/app/layout.rs`. Tanto en modo **Uniforme** como **Justificado** (con proporción base `4:3` / `FOLDER_ASPECT_X1000 = 1333` y vector `folder_tile_widths`), las imágenes/videos continúan en los espacios restantes de la última fila de carpetas sin salto forzado ni huecos. Adaptados `media_row_index`, `ScrollAnchor`, `SelectionState` (aislamiento de columnas multimedia con `col = folder_count + local`), navegación vertical por columna visual (`move_focus`), `PageLru`, overscan y `settle_visible_rows` en `src/app/grid_model.rs`.
- **Scrollbar oscura minimalista (`DarkScrollBar`):** Añadidos tokens de scrollbar en `ui/theme.slint` y el componente interactivo reutilizable `DarkScrollBar` en `ui/components/widgets.slint` (sin flechas, thumb 6→8 px en hover/arrastre, salto por clic en pista, rueda sobre la barra y auto-ocultado). Reemplazadas las scrollbars nativas en `ui/views/gallery_view.slint` (sincronizada con `list-scroll-y`, virtualización y sin colisionar con la barra de años Timeline), `ui/dialogs/overlays.slint` (`SettingsModal` con margen derecho de 18 px para no montar sobre botones ni `"Interfaz Slint"`, y `CoverPickerModal`), `ui/views/sidebar.slint` y paneles laterales de `ui/views/viewer_overlay.slint`.
- **Scroll y carga de `CoverPickerModal`:** Migrada la cuadrícula de candidatas en `ui/dialogs/overlays.slint` a un `Flickable` real anclado en `y: 0` con `content-height` exacto y `DarkScrollBar`, evitando recortes en la primera y última fila y permitiendo desplazamiento fluido por rueda y barra. En Rust (`src/app/actions.rs`, `src/db/queries.rs`, `src/app/gallery.rs`, `src/app/grid_model.rs`), ampliado el límite de candidatas a 60 (máx. 120 en query), agrupada su carga en un único lote `lookup_or_request_extra_thumbs` sin cancelación por viewport y re-sincronización ante recargas en segundo plano.
- **Pruebas y verificación:** Añadidos tests unitarios para filas mixtas carpetas+media en modos `Uniform` y `Justified`, eliminación de "Volver", `ScrollAnchor` y aislamiento de selección/foco vertical en filas mixtas (`src/app/layout.rs`, `src/app/grid_model.rs`). Verificado `cargo check --all-targets` (0 warnings) y `cargo test` (**73/73** tests pasando).

### 2026-12-13 — Documentación inicial completa y cierre de optimización de miniaturas (Bloques 1–5)
- **Bloque 1 (Cancelación y prioridad por viewport):** Añadidos `ViewportWindow` atómica, `ThumbCancelToken` por fila/generación, cola priorizada en vivo por distancia al centro + LIFO en `src/thumbs/scheduler.rs`, detección de `fast_scrolling` y `settle_visible_rows()` in-place en `src/app/grid_model.rs`.
- **Bloque 2 (Aislamiento de carriles + Windows Shell):** Separados 3 pools aislados (`l2_fast_pool` SQLite batch `rarray`, `l3_image_pool` imágenes nativas Rust, `l3_slow_pool` videos + HEIC/AVIF) en `src/thumbs/mod.rs` y eliminado el doble decode en `src/win_shell.rs`.
- **Bloque 3 (Decodificación rápida en Rust puro):** Creado `src/thumbs/jpeg_codec.rs` (`zune-jpeg` directo a `RGBA8` SIMD, ruta híbrida `jpeg-decoder` IDCT para > 12 MP, `jpeg-encoder` encapsulado y preparado para futura feature `turbojpeg`), omitido EXIF en BMP/GIF/ICO y fast-path IFD1 en `src/thumbs/decode.rs`, selección de preview RAW mínima suficiente en `src/media_decode.rs`, FFmpeg PAM raw con fallback compatible y cancelación reactiva, `EncodeQueue` con yield automático si hay P0 esperando en L3 y prioridad `THREAD_PRIORITY_BELOW_NORMAL` en encoder/escritor.
- **Bloque 4 (Overscan asimétrico y pausa cooperativa):** Cinemática EMA con histéresis (`28 px`), ventana asimétrica (~1.75 pantallas adelante / ~0.75 atrás), subordinación estricta P1 < P0 con promoción atómica P1→P0, paginación bidireccional en `PageLru`, y pausa cooperativa de `dim_indexer` + recargas diferidas en `src/app/gallery.rs`, `src/app/mod.rs` y `src/main.rs`.
- **Bloque 5 (Caché L1.5 sharded, batching UI y afinación SQLite):** Reemplazado `HotThumbCache` por `ShardedCompressedCache` (16 shards, 64 MB `Arc<[u8]>`) consultado antes de SQLite y cero lectura L1.5 en hilo UI (`src/thumbs/scheduler.rs`, `src/thumbs/mod.rs`, `src/cache.rs`, `src/app/viewer.rs`); añadido `ThumbUiBatcher` (ventana `10 ms`, coalescing por fila y descarte de generaciones/filas obsoletas en `src/app/grid_model.rs`); afinado `src/thumbs/disk_cache.rs` (`mmap_size = 1 GB` 64-bit, `INSERT OR IGNORE` sin `SELECT` previo, `DELETE RETURNING`, purga LRU incremental en tandas acotadas).
- **Documentación:** Creado `ARCHITECTURE.md` como mapa integral del proyecto y registro obligatorio de cambios.
- **Verificación:** `cargo check --all-targets` (0 warnings) y `cargo test` (**71/71** tests pasando).
```
