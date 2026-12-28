# Machine-written translation. It needs review by a native speaker.

## Shared

online = En línea
name-with-hint = { $name } ({ $hint })
new-chat = Nuevo chat
new-folder = Nueva carpeta
rename = Renombrar
appearance-dark = Oscuro
appearance-light = Claro
reset = Restablecer

## Relative time

time-now = ahora
time-minutes = { $count } min
time-hours = { $count } h
time-days = { $count } d

## Workspace modes

mode-chat = Chat
mode-arena = Arena
mode-settings = Ajustes

## Title bar

titlebar-toggle-sidebar = Mostrar u ocultar la barra lateral
titlebar-mode-switcher = Selector de modo del espacio de trabajo
titlebar-open-quick-ask = Abrir Pregunta rápida
titlebar-quick-ask = Pregunta rápida
titlebar-shortcuts = Atajos de teclado
titlebar-toggle-theme = Cambiar el tema de color
titlebar-toggle-theme-tip = Cambiar entre tema oscuro y claro
titlebar-toggle-inspector = Mostrar u ocultar el inspector
titlebar-open-settings = Abrir Ajustes

## Sidebar

sidebar-collapsed = Barra lateral contraída
sidebar-label = Barra lateral de chats
sidebar-list = Chats
sidebar-new-chat = Nuevo chat
sidebar-search-all = Buscar en todos los chats
sidebar-arena-mode = Modo Arena
sidebar-filter = Filtrar chats
sidebar-this-month = Este mes
sidebar-spend = Gasto mensual: { $spent } / { $budget } ({ $percent }, { $status })
sidebar-spend-ok = correcto
sidebar-spend-warning = aviso
sidebar-spend-over = presupuesto superado
sidebar-pinned = FIJADOS
sidebar-folders = CARPETAS
sidebar-folders-label = Carpetas
sidebar-today = HOY
sidebar-yesterday = AYER
sidebar-create-folder = Crear carpeta nueva
sidebar-folder-name = Nombre de la carpeta nueva
sidebar-create-folder-confirm = Confirmar la creación de la carpeta
sidebar-create-folder-cancel = Cancelar la creación de la carpeta
sidebar-add-folder = Añadir carpeta
sidebar-rename-folder = Renombrar carpeta
sidebar-rename-folder-confirm = Confirmar el nombre de la carpeta
sidebar-rename-folder-index = Renombrar carpeta { $name }
sidebar-delete-folder-index = Eliminar carpeta { $name }
sidebar-rename-chat = Renombrar chat
sidebar-rename-chat-save = Guardar el nombre
sidebar-rename-chat-cancel = Cancelar el cambio de nombre
sidebar-thread-actions = Acciones del chat { $name }
sidebar-pin = Fijar
sidebar-unpin = Desfijar
sidebar-fork = Duplicar chat
sidebar-open-window = Abrir en una ventana nueva
sidebar-delete-chat = Eliminar chat
sidebar-delete-chat-name = Eliminar chat { $name }
sidebar-delete-chat-tip = Eliminar chat { $name } y sus ramas
sidebar-unfile = Sacar de la carpeta
sidebar-unfile-name = Sacar de la carpeta { $name }
sidebar-empty = Aún no hay chats
sidebar-empty-hint = Empieza uno con «Nuevo chat». Tus chats aparecerán aquí.
sidebar-no-matches = Ningún chat coincide con «{ $query }»
sidebar-no-matches-hint = Este campo filtra por título. Para buscar en el texto de los mensajes, elige «Search chats» en la paleta de comandos (Command Palette).
sidebar-clear-search = Borrar la búsqueda

## Input placeholders

placeholder-search = Buscar
placeholder-composer = Pregunta lo que quieras
placeholder-arena-composer = Envía un mensaje a todas las columnas de Arena…
placeholder-quick-ask = Pregunta a Shale…
placeholder-palette = Escribe un comando, modelo, preajuste o tema…
placeholder-model-filter = Filtrar modelos o proveedores…
placeholder-global-search = Buscar en todos los chats…
placeholder-find = Buscar en el chat…
placeholder-folder-name = Nombre de la carpeta…
placeholder-rename = Título nuevo…

## Empty state

empty-label = Bienvenida del chat nuevo
empty-title = ¿Qué vamos a crear?
empty-subtitle = Primero lo local. Cualquier modelo. Tus claves se quedan en el llavero del sistema.
empty-import = Importar chats
empty-import-desc = ChatGPT, Claude, Cherry Studio, Chatbox y Open WebUI
empty-local = Conectar modelos locales
empty-local-online =
    { $count ->
        [one] { $count } entorno local en línea, listo para chatear
       *[other] { $count } entornos locales en línea, listos para chatear
    }
empty-local-ollama = Ollama detectado en :11434. Busca más entornos
empty-local-discover = Detecta Ollama, LM Studio, vLLM y llama.cpp
empty-local-online-hint = en línea
empty-arena = Abrir Arena con 4 modelos
empty-arena-desc = Compara Claude, GPT, Gemini y Llama local en paralelo

## Settings navigation

settings-label = Espacio de ajustes
settings-content = Contenido de los ajustes
settings-nav-heading = AJUSTES
settings-tab-general = General
settings-tab-providers = Proveedores
settings-tab-mcp = Servidores MCP
settings-tab-appearance = Apariencia
settings-tab-presets = Preajustes
settings-tab-prompts = Prompts
settings-tab-keybindings = Atajos de teclado
settings-tab-usage = Uso y coste
settings-tab-data = Datos

## Settings: General

general-subtitle = Envío de mensajes, densidad, tamaño de letra y actualizaciones que respetan tu privacidad.
general-language = Idioma
general-language-desc = Idioma de la interfaz. Lo que aún no está traducido aparece en inglés.
general-language-unreviewed = { $language } (sin revisar por un hablante nativo)
general-send = Atajo para enviar
general-send-desc = Elige si Enter envía el mensaje o inserta un salto de línea.
general-send-with = { $shortcut } envía
general-font-size = Tamaño de letra de la interfaz
general-font-size-desc = El mismo zoom que en Apariencia: barra de título, barra lateral, navegación de los ajustes, mensajes, cuadro de texto y botones ({ $increase } / { $decrease } / { $reset }).
general-font-size-option = Tamaño de letra { $size }px
general-density = Filas compactas
general-density-desc = Menos espacio en la barra lateral, los mensajes y el inspector.
general-perf = Mostrar el rendimiento en la barra de título
general-perf-desc = Muestra en directo el uso de memoria y los fotogramas por segundo.
general-timestamps = Mostrar la hora de los mensajes
general-timestamps-desc = Muestra la hora de envío junto al encabezado de cada mensaje.
general-auto-title = Titular automáticamente los chats nuevos
general-auto-title-desc = Resume tu primer mensaje en un título corto para la barra lateral.
general-auto-title-off = No
general-auto-title-active = Modelo activo
general-auto-title-fast = Modelo auxiliar rápido
general-response-wait = Tiempo de espera del servidor del modelo
general-response-wait-desc = Detiene una solicitud si el servidor no ha empezado a responder en este tiempo. Los modelos locales lentos pueden necesitar más. Una vez empezada la respuesta, se sigue deteniendo tras 60 segundos sin datos.
general-max-tool-rounds = Máximo de rondas de herramientas por turno
general-max-tool-rounds-desc = Máximo de rondas del proveedor por turno al llamar herramientas ({ $min }–{ $max }). Al alcanzarlo, Shale se pausa y te permite continuar con otro lote.
general-max-tool-rounds-dec = Disminuir el máximo de rondas de herramientas
general-max-tool-rounds-inc = Aumentar el máximo de rondas de herramientas
general-max-tool-rounds-value = Máximo de rondas de herramientas: { $count }
general-auto-context = Manejo del límite de contexto
general-auto-context-desc = Elige qué ocurre cuando un chat supera la ventana de contexto del modelo. La autocompactación también reintenta una vez si el proveedor informa un error de longitud de contexto.
general-auto-context-off = Preguntar primero
general-auto-context-compact = Autocompactar
general-auto-context-drop = Omitir antiguos
general-auto-compact-threshold = Umbral de autocompactación
general-auto-compact-threshold-desc = Empieza a resumir los turnos anteriores cuando el uso estimado del contexto alcance esta proporción de la ventana del modelo.
general-updates-label = Actualizaciones de software
general-updates = Actualizaciones
general-updates-local = Aún no se han buscado actualizaciones
general-updates-local-desc = Sin telemetría en segundo plano ni búsqueda automática de actualizaciones.
general-updates-check = Buscar actualizaciones
general-updates-checking = Consultando las versiones de GitHub (verificadas con SHA-256)…
general-updates-current = Todo está al día (Shale v{ $version } · canal de versiones verificado con SHA-256).
general-updates-found = Actualización disponible: Shale v{ $version } ({ $tag }).
general-updates-failed = No se pudo buscar actualizaciones: { $message }
general-updates-available = Actualización disponible { $tag }
general-updates-release = Versión { $tag }
general-updates-startup = Buscar actualizaciones al iniciar
general-updates-startup-desc = Desactivado de forma predeterminada. Comprueba una vez al iniciar las versiones firmadas de GitHub, salvo con un perfil solo local.
general-updates-open-release = Abrir página de versión
general-updates-installer = Instalador: { $name }
general-updates-copy-sha256 = Copiar SHA-256
general-updates-download-verify = Descargar y verificar
general-updates-cancel-download = Cancelar
general-updates-downloading = Descargando…
general-updates-downloading-bytes = Descargando… { $received }
general-updates-downloading-progress = Descargando… { $received } / { $total }
general-updates-verifying = Verificando SHA-256…
general-updates-verified = SHA-256 verificado y guardado en { $path }
general-updates-reveal-file = Mostrar archivo
general-updates-download-cancelled = Descarga cancelada.
general-updates-download-failed = Error de descarga: { $message }

## Settings: Appearance

appearance-label = Apariencia y temas
appearance-subtitle = Temas, tamaño de texto y contraste.
appearance-theme-tile = Tema { $name }
appearance-builtin = TEMAS INTEGRADOS ({ $count })
appearance-imported = TEMAS DE ZED IMPORTADOS
appearance-import = Importar un tema JSON de Zed
appearance-import-desc = Pega cualquier tema JSON estándar de Zed para verlo y aplicarlo al instante.
appearance-import-input = JSON del tema de Zed
appearance-import-apply = Aplicar tema de Zed
appearance-applied = Tema aplicado
appearance-applied-body = Tema activo: { $name }
appearance-invalid = Tema de Zed no válido
appearance-typography-label = Tipografía y lectura
appearance-typography = Tipografía y lectura
appearance-typography-desc = Ajusta al instante el tamaño del texto y del código, el interlineado y el zoom.
appearance-prose = Tamaño del texto (12–20 px)
appearance-prose-dec = Reducir el tamaño del texto
appearance-prose-inc = Aumentar el tamaño del texto
appearance-prose-value = Tamaño del texto { $size }px
appearance-code = Tamaño del código (11–18 px)
appearance-code-dec = Reducir el tamaño del código
appearance-code-inc = Aumentar el tamaño del código
appearance-code-value = Tamaño del código { $size }px
appearance-line-height = Interlineado ({ $min }–{ $max })
appearance-line-height-dec = Reducir el interlineado
appearance-line-height-inc = Aumentar el interlineado
appearance-line-height-value = Interlineado { $value }
appearance-zoom = Zoom de la interfaz ({ $increase } / { $decrease } / { $reset })
appearance-zoom-out = Alejar
appearance-zoom-in = Acercar
appearance-zoom-value = Zoom de la interfaz { $percent }
appearance-zoom-reset = Restablecer el zoom
appearance-preview-label = Vista previa de la tipografía
appearance-preview = VISTA PREVIA
appearance-preview-text = La tipografía nativa se escala con suavidad en textos, títulos y código en línea.
appearance-a11y-label = Ajustes de accesibilidad
appearance-a11y = Accesibilidad
appearance-a11y-desc = Comodidad ante el movimiento e indicadores de foco bien visibles.
appearance-motion = Reducir movimiento
appearance-motion-desc = Desactiva el fundido del texto, la animación de los minigráficos y el rebote de los paneles.
appearance-focus = Mostrar siempre el contorno de foco
appearance-focus-desc = Dibuja contornos nítidos de 2px y alto contraste en los controles manejados con el teclado.

## Historial de Pregunta rápida

quick-ask-recent = Recientes
quick-ask-recent-label = Preguntas rápidas recientes
quick-ask-undo = Deshacer
quick-ask-dismissed = Cerrado: { $prompt }
quick-ask-clear-history = Limpiar
quick-ask-remove-entry = Quitar de recientes
quick-ask-promote-entry = Abrir en chat completo
quick-ask-status-stopped = Detenido
quick-ask-status-error = Error
quick-ask-status-ended-early = Finalizado antes

## Schema upgrade guard

schema-updated-restart-banner = Shale se actualizó; reinicia para continuar.

## Recuperación de errores

err-auth-missing = No hay ninguna clave API configurada para { $provider }. Añádela en Ajustes → Proveedores.
err-auth-invalid = La clave API de { $provider } no es válida. Actualízala en Ajustes → Proveedores.
err-rate-limited = Se alcanzó el límite de solicitudes o la cuota de { $provider }. Vuelve a intentarlo en breve.
err-rate-limited-wait = Se alcanzó el límite de solicitudes o la cuota de { $provider }. Vuelve a intentarlo en { $seconds } s.
err-context-too-long = Este chat es demasiado largo para { $model }. Compacta la rama o cambia de modelo.
err-model-not-found = { $model } no está disponible en { $provider }. Cambia de modelo o revisa los ajustes del proveedor.
err-model-fallback = este modelo
err-unreachable-local = No se puede conectar con { $provider } en { $url }. Asegúrate de que esté en ejecución.
err-unreachable-local-ollama = No se puede conectar con { $provider } en { $url }. Inícialo con `ollama serve` y vuelve a intentarlo.
err-unreachable-remote = No se puede conectar con { $provider } en { $url }. Comprueba tu conexión y vuelve a intentarlo.
err-unreachable-generic = No se puede conectar con { $provider }. Comprueba tu conexión y vuelve a intentarlo.
err-content-filter = { $provider } bloqueó esta solicitud por su filtro de contenido.
err-overloaded = { $provider } está temporalmente sobrecargado. Vuelve a intentarlo en breve.
err-overloaded-wait = { $provider } está temporalmente sobrecargado. Vuelve a intentarlo en { $seconds } s.
err-provider-rejected = { $provider } terminó la respuesta con un error. Vuelve a intentarlo o revisa los detalles.
err-interrupted = Se perdió la conexión antes de que { $provider } terminara de responder. Vuelve a intentarlo.
err-other = Algo salió mal con { $provider }.
err-details-show = Detalles
err-details-hide = Ocultar detalles
err-action-open-settings = Abrir ajustes del proveedor
err-action-add-api-key = Añadir clave API
err-action-retry = Reintentar
err-action-compact-branch = Compactar rama
err-action-switch-model = Cambiar modelo
err-action-rescan-local = Volver a buscar servidores locales

## Global search

search-archived-exclude = Archivados
search-archived-include = + Archivados
search-archived-only = Solo archivados
search-archived-exclude-aria = Chats archivados ocultos; activar para incluir chats archivados
search-archived-include-aria = Chats archivados incluidos; activar para mostrar solo chats archivados
search-archived-only-aria = Solo chats archivados; activar para ocultar chats archivados
search-badge-archived = Archivado
search-filter-tag-aria = Filtrar por etiqueta { $tag }
search-filter-folder-aria = Filtrar por carpeta { $folder }

## Settings: Data maintenance

data-maintenance-title = Mantenimiento de la base de datos
data-maintenance-desc = Compacta bases de datos antiguas para recuperar espacio en disco o revisa el almacenamiento de adjuntos y elimina blobs sin referencias sin perder datos.
data-maintenance-status-legacy-large = La base de datos antigua ({ $size }) supera el límite automático de 256 MiB. La compactación manual necesita unos { $required } de espacio libre y se puede cancelar.
data-maintenance-status-legacy = La base de datos antigua ({ $size }) se puede compactar para activar la recuperación automática de espacio (necesita unos { $required } de espacio libre).
data-maintenance-status-ok = Tamaño de la base de datos: { $size }. La recuperación automática de espacio está activa.
data-maintenance-compact-btn = Compactar base de datos
data-maintenance-compacting = Compactando base de datos…
data-maintenance-cancel-btn = Cancelar
data-maintenance-gc-btn = Limpiar blobs de adjuntos
data-maintenance-gc-running = Revisando blobs de adjuntos…
data-maintenance-compact-done = Compactada de { $before } a { $after }.
data-maintenance-compact-not-needed = La recuperación automática de espacio ya está activa ({ $pages } páginas libres recuperadas).
data-maintenance-compact-no-space = Espacio libre insuficiente: se necesitan { $required }, disponibles { $available }.
data-maintenance-compact-no-space-unknown = Espacio libre insuficiente: se necesitan { $required } (no se pudo comprobar el espacio disponible).
data-maintenance-compact-cancelled = Compactación cancelada. La base de datos no se modificó.
data-maintenance-compact-failed = Error al compactar: { $reason }
data-maintenance-gc-clean = El almacenamiento de adjuntos es consistente ({ $blobs } blobs).
data-maintenance-gc-summary = Se eliminaron { $deleted } blobs sin uso ({ $reclaimed }), se reconstruyeron { $rebuilt } enlaces, se eliminaron { $stale } enlaces obsoletos, { $dangling } referencias huérfanas.
data-maintenance-gc-summary-unreadable = Se eliminaron { $deleted } blobs sin uso ({ $reclaimed }), se reconstruyeron { $rebuilt } enlaces, se eliminaron { $stale } enlaces obsoletos, { $dangling } referencias huérfanas, { $unreadable } filas de mensajes ilegibles conservadas.

## Anuncios para lector de pantalla

a11y-arena-blind-on = Modo ciego activado
a11y-arena-blind-off = Modo ciego desactivado
a11y-arena-blind-revealed = Identidades de los modelos reveladas
a11y-sidebar-selection-count =
    { $count ->
        [one] { $count } chat seleccionado
       *[other] { $count } chats seleccionados
    }
a11y-sidebar-selection-cleared = Selección limpiada
a11y-sidebar-archived =
    { $count ->
        [one] { $count } chat archivado
       *[other] { $count } chats archivados
    }
a11y-sidebar-unarchived =
    { $count ->
        [one] { $count } chat desarchivado
       *[other] { $count } chats desarchivados
    }
a11y-sidebar-pinned =
    { $count ->
        [one] { $count } chat fijado
       *[other] { $count } chats fijados
    }
a11y-sidebar-unpinned =
    { $count ->
        [one] { $count } chat desfijado
       *[other] { $count } chats desfijados
    }
a11y-sidebar-moved-to-folder =
    { $count ->
        [one] { $count } chat movido a { $folder }
       *[other] { $count } chats movidos a { $folder }
    }
a11y-sidebar-unfiled =
    { $count ->
        [one] { $count } chat quitado de la carpeta
       *[other] { $count } chats quitados de la carpeta
    }
a11y-sidebar-tag-added = Etiqueta { $tag } añadida
a11y-sidebar-tag-removed = Etiqueta { $tag } quitada
a11y-inspector-tab-overview = Inspector: Resumen
a11y-inspector-tab-message = Inspector: Mensaje
a11y-inspector-tab-request = Inspector: Solicitud
a11y-inspector-request-loading = Cargando instantánea de solicitud…
a11y-inspector-request-loaded = Instantánea de solicitud cargada
a11y-inspector-request-unavailable = No hay instantánea de solicitud registrada
a11y-keybinding-recording-global = Grabando atajo global. Pulsa las teclas o Escape para cancelar.
a11y-keybinding-recording-action = Grabando atajo para { $action }. Pulsa las teclas o Escape para cancelar.
a11y-keybinding-recording-canceled = Grabación de atajo cancelada
a11y-keybinding-global-saved = Atajo global guardado: { $shortcut }
a11y-keybinding-action-saved = Atajo guardado para { $action }: { $shortcut }
a11y-keybinding-action-reset = Atajo restablecido para { $action }
a11y-keybinding-all-reset = Todos los atajos restablecidos a los valores predeterminados
a11y-keybinding-global-conflict = Conflicto de atajo global: { $message }
a11y-keybinding-in-app-conflict = Conflicto de atajo en la aplicación: { $message }
