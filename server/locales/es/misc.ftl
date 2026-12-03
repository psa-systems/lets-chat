# LC-188: Catálogo en español del chrome de inicio, búsqueda, actividad y voz.
# Debe definir los mismos ids que en/misc.ftl.

## Home / welcome
home-page-title = Inicio
home-welcome = Bienvenido,
home-pick-dm-prefix = Elige un MD en la barra lateral, o
home-create-join-link = crea o únete a un enclave
home-pick-dm-suffix = para chatear en salas.
home-pending-invitations-prefix = Invitaciones pendientes:
home-pending-invitations-link = ver
home-pending-invitations-suffix = .
# LC-372: rediseño del estado vacío de bienvenida.
home-subtitle = Retoma una conversación o empieza algo nuevo.
home-action-dm-title = Iniciar un mensaje directo
home-action-dm-desc = Busca a alguien con quien chatear.
home-action-discover-title = Descubrir o crear un enclave
home-action-discover-desc = Únete a una comunidad o crea la tuya.
home-action-invitations-title = Ver invitaciones
home-action-invitations-desc = Mira los enclaves a los que te han invitado.
# LC-575: tarjetas del panel de inicio (ponerse al día).
home-dash-heading = Ponte al día
home-dash-subtitle = Lo que pasó en tu espacio de trabajo desde la última vez que estuviste aquí.
home-dash-catchup = Canales sin leer
home-dash-mentions = Menciones
home-dash-threads = Hilos
home-dash-dms = Mensajes directos
home-dash-drafts = Borradores
home-dash-empty-catchup = No hay canales sin leer. Estás al día.
home-dash-empty-mentions = No hay menciones sin leer.
home-dash-empty-threads = No hay hilos seguidos con respuestas nuevas.
home-dash-empty-dms = No hay mensajes directos sin leer.
home-dash-empty-drafts = No hay borradores guardados.
home-dash-unread-aria = sin leer
home-dash-mentions-aria = menciones
home-dash-replies-aria = respuestas nuevas
# LC-703 / LC-704: etiqueta de vista previa cuando el mensaje sin leer mas
# reciente no tiene texto (solo adjunto). Las etiquetas por tipo siguen el orden
# de render del historial; -attachment es la reserva generica.
home-dash-preview-attachment = 📎 Adjunto
home-dash-preview-image = 🖼 Imagen
home-dash-preview-video = 🎞 Vídeo
home-dash-preview-voice = 🎤 Mensaje de voz
home-dash-preview-file = 📎 Archivo
# LC-705: tarjeta de resumen con IA "Ponerme al día" en el panel de inicio.
home-catchup-ai-heading = Ponerme al día
home-catchup-ai-scope = Un resumen rápido con IA de todo lo que te perdiste en tu espacio de trabajo.
home-catchup-ai-caught-up = Estás al día. No hay nada sin leer en tu espacio de trabajo.
# LC-706: panel compuesto - saludo, acciones rápidas y la franja discreta
# "todo al día" que agrupa las secciones vacías.
home-greeting-morning = Buenos días,
home-greeting-afternoon = Buenas tardes,
home-greeting-evening = Buenas noches,
home-greeting-fallback = Bienvenido de nuevo,
home-quick-new-message = Nuevo mensaje
home-quick-jump-room = Ir a una sala
home-quick-resume-draft = Retomar el último borrador
home-quiet-heading = Todo al día
# LC-707: resumen compacto "tu semana" en el saludo - el número va en línea,
# estas son las etiquetas finales.
home-glance-messages = mensajes esta semana
home-glance-kudos = felicitaciones esta semana

## Message search results
search-no-results = Sin resultados.
# LC-312: saved searches
search-save = Guardar búsqueda
search-saved = Guardada
search-saved-heading = Búsquedas guardadas
search-saved-remove = Quitar búsqueda guardada
# LC-699: room-header search polish.
search-scope-room = En esta sala
search-scope-enclave = En este espacio
search-scope-all = Todas las conversaciones
search-clear = Limpiar búsqueda
search-searching = Buscando...

## People search results
people-no-results = No hay personas coincidentes.
people-you = (tú)

## LC-393: transcripción de llamadas
transcript-page-title = Transcripción de la llamada
transcript-heading = Transcripción de la llamada
transcript-in-progress = en curso
transcript-empty = No se capturó ningún audio.
transcript-toggle = Iniciar transcripción
transcript-toggle-on = Detener transcripción
transcript-banner = Esta llamada se está transcribiendo
transcript-unsupported = La transcripción en vivo no es compatible con este navegador.
# LC-394: archivo de transcripciones
transcript-index-title = Transcripciones
transcript-index-heading = Transcripciones de llamadas
transcript-index-empty = Aún no hay transcripciones. Activa la transcripción durante una llamada para guardarla aquí.
transcript-kind-dm = Llamada directa
transcript-kind-voice = Canal de voz
transcript-lines = líneas
# LC-395: búsqueda + exportación
transcript-search-placeholder = Buscar transcripciones...
transcript-search-empty = Ninguna transcripción coincide con tu búsqueda.
# LC-440: gestión de la lista (eliminar, limpiar, filtrar)
transcript-index-empty-content = Aún no hay transcripciones con contenido.
transcript-delete = Eliminar transcripción
transcript-delete-confirm = ¿Eliminar esta transcripción? Esto no se puede deshacer.
transcript-deleted = Transcripción eliminada
transcript-delete-empty = Eliminar vacías
transcript-delete-empty-confirm = ¿Eliminar todas las transcripciones vacías (0 líneas)? Esto no se puede deshacer.
transcript-deleted-n = Se eliminaron %count% transcripciones vacías
transcript-hide-empty = Ocultar vacías
transcript-hide-empty-tip = Ocultar transcripciones de 0 líneas
transcript-download = Descargar
transcript-download-txt = Texto (.txt)
transcript-download-vtt = WebVTT (.vtt)
# LC-629: the uncorrected recognition, preserved alongside the AI-corrected text
transcript-download-raw = Original (.txt)
# LC-396: resumen con IA
transcript-summary-heading = Resumen con IA
transcript-summary-generate = Resumir
transcript-summary-regenerate = Regenerar
transcript-summary-working = Resumiendo...
# LC-659: subtítulo de alcance, etiqueta de "leyendo" por etapas y aviso, para
# igualar el resumen "Ponerte al día" de la sala.
transcript-summary-scope = Resumen de esta llamada
transcript-summary-reading = Leyendo la transcripción...
transcript-summary-disclaimer = Generado por IA a partir de esta transcripción. Puede estar incompleto.
# LC-664: resumen personal "qué me perdí".
transcript-brief-heading = Qué me perdí
transcript-brief-scope = Personalizado para ti
transcript-brief-generate = Ponerme al día
transcript-brief-regenerate = Regenerar
transcript-brief-reading = Leyendo la transcripción...
transcript-brief-disclaimer = Generado por IA y personalizado para ti. Puede estar incompleto.
# LC-1135: convertir los puntos de acción de la transcripción en incidencias de YouTrack.
youtrack-heading = Incidencias de esta llamada
youtrack-scope = Propuestas desde la transcripción; revisa antes de crear
youtrack-empty = Aún no hay incidencias propuestas. Genéralas desde la transcripción y revísalas antes de crearlas.
youtrack-propose-button = Proponer incidencias
youtrack-regenerate-button = Regenerar propuestas
youtrack-file-button = Crear aceptadas
youtrack-accept-label = Crear esta incidencia
youtrack-summary-label = Resumen de la incidencia
youtrack-assignee-label = Responsable
youtrack-assignee-placeholder = Usuario de YouTrack (opcional)
youtrack-source-label = Líneas de origen
youtrack-disclaimer = Propuestas por IA a partir de esta transcripción. Revisa cada incidencia antes de crearla; no se crea nada sin tu aprobación.

## Activity page
activity-page-title = Actividad
activity-heading = Actividad
# LC-750 (F28): accessible name for the filter-pill <nav> landmark.
activity-filter-label = Filtro de actividad
activity-tab-all = Todo
activity-tab-mentions = Menciones
activity-tab-replies = Respuestas
activity-tab-reactions = Reacciones
activity-new = ↑ Nueva actividad: haz clic para actualizar
activity-empty = Nada que ver aquí. Las nuevas menciones, respuestas y reacciones aparecerán a medida que ocurran.
activity-reacted-prefix = reaccionó
activity-reacted-suffix = a tu mensaje
activity-replied = respondió a tu mensaje
activity-mentioned = te mencionó

## Voice page
voice-badge = voz
voice-join = Unirse a la voz
voice-mute = Silenciar
# LC-1196: shown (and announced) when you are talking while your mic is muted.
voice-muted-nudge = Tienes el micrófono silenciado
voice-start-video = Iniciar vídeo
voice-share-screen = Compartir pantalla
voice-raise-hand = Levantar la mano
voice-hands-raised = Manos levantadas
voice-lower-all-hands = Bajar todas
voice-switch-share = Cambiar fuente
voice-leave = Salir
voice-devices = Dispositivos de llamada
voice-choose-devices = Elegir dispositivos de llamada
voice-lobby-heading-one = Alguien está en esta llamada
voice-lobby-heading-other = personas en esta llamada
voice-lobby-empty-title = Aún no hay nadie aquí
voice-lobby-empty-sub = Sé el primero en empezar la llamada
voice-transcript-panel = Transcripción
voice-transcribe-tip = Iniciar o detener la transcripción
voice-transcript-tip = Mostrar u ocultar el panel de transcripción
voice-transcript-close = Cerrar transcripción
voice-diag-title = Diagnóstico
voice-jump-live = Ir a lo último
# LC-1133: buscar en la transcripción en vivo durante una llamada.
voice-transcript-search-placeholder = Buscar en la transcripción
voice-transcript-search-label = Buscar en la transcripción en vivo
voice-transcript-matches = coincidencias
# LC-1123: chat de texto dentro de la llamada.
voice-chat-label = Chat
voice-chat-tip = Abrir chat
voice-chat-send = Enviar
voice-chat-placeholder = Escribe a la llamada
voice-chat-input-label = Mensaje de chat
# LC-1209: shown in the in-call chat only while transcription is recording.
voice-chat-transcript-note = La transcripción está activa: los mensajes que envías se guardan en la transcripción de la llamada.
# LC-1195: the unified call dock (tabbed chat / transcript / diagnostics).
voice-dock-label = Paneles de llamada
voice-dock-collapse = Contraer panel
voice-transcript-empty-title = Aún no hay transcripción
voice-transcript-empty-sub = Escuchando: el audio hablado aparecerá aquí.
voice-transcript-empty-off-title = La transcripción está desactivada
voice-transcript-empty-off-sub = Inicia la transcripción para capturar esta llamada.
# LC-590: shown in the drawer when a clip fails server-side transcription.
voice-transcript-clip-failed = No se pudo transcribir parte del audio. Los subtítulos pueden estar incompletos.
# LC-765: la transcripción es captura local por cliente (cada navegador
# transcribe solo su propio micrófono). Activarla ahora la activa
# automáticamente para todos en la llamada, incluidos los que se unen más
# tarde, así que la Transcripción de una persona cubre toda la llamada.
# LC-962: el motor Fast transcribe en el dispositivo, pero el motor Accurate
# envía los clips del micrófono a este servidor, así que esta cadena ya no
# puede afirmar una transcripción universal solo en el dispositivo.
voice-transcript-local-only = Solo se transcribe tu propio micrófono, nunca el de otra persona directamente.
voice-transcript-consent = Iniciar la transcripción la activa para todos en la llamada, incluidas las personas que se unan más tarde.
voice-transcribe-confirm-label = Confirmar el inicio de la transcripción
voice-transcribe-confirm-body = Esto transcribe la llamada para todos, incluidas las personas que se unan más tarde. ¿Iniciar?
# LC-860: los subtítulos en vivo son una presentación distinta, sin garantía de
# precisión; la transcripción guardada se genera por separado y nunca contiene
# este texto en vivo.
voice-caption-live-note = Los subtítulos en vivo son aproximados. La transcripción guardada se genera por separado.
# LC-843: engine preference shown only to clients that have both engines.
voice-engine-label = Motor
voice-engine-fast = Rápido (instantáneo, en el navegador)
voice-engine-accurate = Preciso (~5s de retraso, en este servidor)
voice-engine-hint = Rápido transcribe en tu navegador; Preciso envía tu audio a este servidor.
voice-in-call = En llamada
# LC-493: huddles ad-hoc (salas de texto de grupo).
huddle-label = Huddle
huddle-start-tip = Inicia o unete a un huddle
huddle-join = Unirse al huddle
huddle-in-call = En el huddle
huddle-empty = Aun no hay nadie en el huddle.
# LC-700: collapse/expand the huddle dock (one label for both states).
huddle-collapse = Contraer o expandir el huddle
# LC-820: el tirador de la parte superior del dock (tambien con teclado: las
# flechas cambian el tamano, Inicio/Fin minimo/maximo, Escape restablece).
huddle-resize = Arrastra para cambiar el tamano del huddle (las flechas tambien funcionan; doble clic para restablecer)
huddle-lobby-one = esta en el huddle
huddle-lobby-other = en el huddle
# LC-822: sacar el huddle a su propia ventana (huddle_popout.js cambia la
# etiqueta a "Traer de vuelta" mientras esta fuera).
huddle-popout = Sacar
# LC-825: reacciones flotantes en una llamada (el boton, el nombre accesible de
# la bandeja y la celda Mas que abre el selector completo).
voice-react = Reaccionar
voice-react-tray = Reacciones
voice-react-more = Mas emojis
# LC-494: plano de control del escenario (oradores vs oyentes + pedir la palabra).
stage-label = Escenario
stage-join = Unirse al escenario
stage-leave = Salir
stage-raise-hand = Pedir la palabra
stage-lower-hand = Bajar la mano
stage-step-down = Dejar de hablar
stage-speakers = Oradores
stage-no-speakers = Aun no hay oradores.
stage-listeners = Oyentes
stage-no-listeners = Aun no hay oyentes.
stage-approve = Aprobar
stage-remove-speaker = Quitar orador
stage-audio-soon = Los roles y la peticion de palabra ya funcionan. El audio llegara pronto (requiere un servidor de medios).
transcript-open = Abrir
transcript-copy = Copiar
transcript-copied = Copiado
