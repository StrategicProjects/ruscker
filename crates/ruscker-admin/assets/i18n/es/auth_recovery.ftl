pw-toggle-show = Mostrar contraseña
pw-toggle-hide = Ocultar contraseña

admin-system-smtp-title = Correo (SMTP) y autoservicio
admin-system-smtp-hint = Configure el servidor SMTP para recuperación de contraseña, invitaciones, bienvenida y solicitudes de acceso.
admin-system-smtp-no-master-key = Defina RUSCKER_MASTER_KEY para guardar una contraseña SMTP cifrada.
admin-system-smtp-enabled = Habilitar envío de correo (SMTP) y recuperación de contraseña
admin-system-access-requests-enabled = Habilitar formulario público de solicitud de acceso
admin-system-smtp-host = Servidor SMTP
admin-system-smtp-port = Puerto
admin-system-smtp-tls = Tipo de conexión
admin-system-smtp-tls-none = Sin cifrado
admin-system-smtp-accept-invalid-certs = Aceptar un certificado no válido del servidor (caducado o emitido para otro nombre). La conexión sigue cifrada, pero el servidor no se verifica: úselo solo para un servidor dentro de su propia red.
admin-system-smtp-from = Remitente
admin-system-smtp-username = Usuario
admin-system-smtp-password = Contraseña
admin-system-smtp-password-ph = Contraseña del servidor SMTP
admin-system-smtp-password-keep = Dejar en blanco para mantener la contraseña actual
admin-system-smtp-clear-password = Eliminar contraseña guardada
admin-system-smtp-public-url = URL pública del portal (para enlaces en correos)
admin-system-smtp-welcome-notice = Mensaje adicional en correo de bienvenida (ej.: aviso de 2FA)
admin-system-smtp-welcome-notice-ph = Opcional: se muestra debajo de la lista de apps, usuario y contraseña.
admin-system-smtp-save = Guardar SMTP
admin-system-smtp-test = Enviar correo de prueba
admin-system-smtp-test-to = Destinatario de prueba
admin-system-smtp-flash-saved = Configuración SMTP guardada.
admin-system-smtp-flash-bad-url = Falta la URL pública del portal o no es válida: es obligatoria para enviar correo (https://, o http:// en localhost, alineada al base-path).
admin-system-smtp-flash-bad-from = Remitente no válido. Use una dirección simple, como no-reply@ejemplo.org.
admin-system-smtp-flash-bad-port = Puerto SMTP inválido (use 1 a 65535).
admin-system-smtp-flash-no-key = RUSCKER_MASTER_KEY no está configurada para cifrar la contraseña SMTP.
admin-system-smtp-flash-test-ok = Correo de prueba aceptado por el servidor SMTP. Compruebe que llega: aceptado aún no es entregado.
admin-system-smtp-flash-test-fail = Error al enviar correo de prueba. Verifique servidor, puerto, TLS y credenciales.
admin-system-smtp-flash-disabled = Habilite y guarde SMTP (servidor y remitente) antes de enviar una prueba.

admin-login-forgot-password = Olvidé mi contraseña
admin-login-request-access = Solicitar acceso
forgot-title = Recuperar contraseña
forgot-help = Ingrese su usuario o correo electrónico para recibir el enlace de restablecimiento.
forgot-identifier-label = Usuario o correo
forgot-identifier-ph = usuario o usted@ejemplo.org
forgot-submit = Enviar instrucciones
forgot-sent = Si la cuenta existe y tiene un correo válido registrado, enviaremos las instrucciones en breve.
forgot-error-empty = Ingrese su usuario o correo electrónico.
forgot-back-login = Volver al inicio de sesión
reset-title = Restablecer contraseña
reset-help = Defina una nueva contraseña que cumpla la política (mín. 8 caracteres, mayúscula, minúscula, dígito y símbolo).
reset-invalid = Este enlace es inválido o ha expirado. Solicite un nuevo restablecimiento.
reset-done = Contraseña restablecida correctamente. Ya puede iniciar sesión con la nueva contraseña.
reset-error-mismatch = Las contraseñas no coinciden.
reset-error-weak = La contraseña no cumple la política (8+ caracteres, mayúscula, minúscula, dígito y símbolo).
reset-password-label = Nueva contraseña
reset-password-ph = Nueva contraseña
reset-confirm-label = Confirmar nueva contraseña
reset-confirm-ph = Repita la nueva contraseña
reset-submit = Guardar nueva contraseña
mail-reset-subject = Restablecimiento de contraseña
mail-reset-body =
    Hola { $username },

    Recibimos una solicitud para restablecer su contraseña. Use el siguiente enlace (válido por { $minutes } minutos):
    { $link }

    Si no solicitó este cambio, ignore este correo.
mail-password-changed-subject = Su contraseña ha sido cambiada
mail-password-changed-body =
    Hola { $username },

    Su contraseña ha sido cambiada correctamente. Si no reconoce esta acción, contacte al administrador de inmediato.
mail-welcome-expires = Úsela pronto: esta contraseña inicial deja de valer { $hours } horas después de emitida, y elegirá la suya en el primer acceso.
mail-welcome-subject = Acceso habilitado al portal
mail-welcome-no-apps = (No hay aplicaciones específicas listadas; ingrese al portal para ver los elementos disponibles.)
mail-welcome-body =
    Hola,

    Su acceso al portal ({ $portal_url }) ha sido creado.

    Usuario: { $username }
    Contraseña inicial: { $password }

    Aplicaciones disponibles:
    { $apps }

admin-nav-access-requests = Solicitudes
req-access-title = Solicitar acceso
req-access-help = Complete sus datos e indique los grupos o aplicaciones que necesita. Un administrador revisará su solicitud.
req-access-help-auth = Indique los grupos adicionales solicitados y una justificación.
req-access-submitted = Solicitud registrada. Recibirá una notificación cuando sea revisada.
req-access-err-username = Nombre de usuario inválido (use solo letras, números, _, ., @ o -).
req-access-err-email = Ingrese un correo electrónico válido.
req-access-err-groups = Indique al menos un grupo solicitado.
req-access-err-justification = Indique una justificación para la solicitud.
req-access-username = Usuario deseado
req-access-fullname = Nombre completo
req-access-fullname-ph = Opcional
req-access-email = Correo electrónico
req-access-setor = Departamento
req-access-setor-ph = Opcional
req-access-groups = Grupos / Aplicaciones solicitados
req-access-groups-ph = Separados por coma (ej.: analisis, reportes)
req-access-justification = Justificación
req-access-justification-ph = Describa el motivo del acceso
req-access-submit = Enviar solicitud
mail-req-received-subject = Solicitud de acceso recibida
mail-req-received-body =
    Hola { $username },

    Recibimos su solicitud de acceso al portal. Fue enviada a revisión y se le notificará por correo cuando haya una decisión.
mail-req-group-approved-subject = Nuevo acceso habilitado
mail-req-group-approved-body =
    Hola { $username },

    Su solicitud de acceso a los grupos ({ $groups }) fue aprobada. Ingrese al portal:
    { $portal_url }
mail-req-rejected-subject = Actualización sobre su solicitud de acceso
mail-req-rejected-body =
    Hola { $username },

    Su solicitud de acceso no fue aprobada en este momento.
    Nota: { $note }
admin-req-title = Solicitudes de acceso
admin-req-subtitle = Revise solicitudes de nuevas cuentas y membresías de grupo.
admin-req-kpi-pending = Pendientes
admin-req-kpi-total = Total
admin-req-empty = No hay solicitudes de acceso registradas.
admin-req-col-user = Solicitante
admin-req-col-groups = Grupos
admin-req-col-justification = Justificación
admin-req-col-status = Estado
admin-req-col-actions = Acciones
admin-req-approve = Aprobar
admin-req-reject = Rechazar
admin-req-reject-note-ph = Motivo (opcional)
admin-req-flash-approved = Solicitud aprobada y acceso habilitado.
admin-req-flash-rejected = Solicitud rechazada.
admin-req-flash-scope-groups = Solo puede aprobar grupos dentro de su ámbito.
admin-req-flash-exists = Ya existe una cuenta con este nombre de usuario.
admin-req-flash-email-exists = Otra cuenta ya usa este correo. Rechace la solicitud o cambie antes esa cuenta.
admin-req-new-account-title = Cuenta creada — primera contraseña
admin-req-new-account-mailed = También se puso en la cola para enviarla a la persona por correo — en cola aún no es entregada, así que confirme con ella que llegó. Es la única vez que se muestra aquí; la cuenta deberá elegir una nueva contraseña en el primer acceso.
admin-req-new-account-not-mailed = NO se envió por correo (el correo está desactivado, la solicitud no tiene dirección o el mensaje no cupo en la cola): entréguela usted mismo a la persona. Es la única vez que se muestra; la cuenta deberá elegir una nueva contraseña en el primer acceso.
admin-req-new-account-username = Usuario
admin-req-new-account-password = Primera contraseña
admin-req-new-account-expires = Esta contraseña inicial deja de valer en { $hours } horas si la cuenta no ha hecho el primer acceso.
admin-req-flash-stale = Esta solicitud ya fue revisada o la cuenta vinculada ya no existe.
admin-req-status-pending = pendiente
admin-req-status-approved = aprobada
admin-req-status-rejected = rechazada
admin-req-note-account-deleted = La cuenta fue eliminada.
admin-req-note-account-gone = La cuenta ya no existe.
admin-req-flash-gone = La cuenta de esta solicitud ya no existe: la solicitud fue cerrada.
admin-req-view-pending = En espera
admin-req-view-reviewed = Revisadas
admin-req-pager = Página { $page } de { $pages }
req-access-username-ph = nombre.apellido
req-access-email-ph = usted@ejemplo.org
mail-smtp-test-subject = Prueba de correo del portal
mail-smtp-test-body = Este es un correo de prueba enviado desde la administración del portal (Sistema), a pedido de { $actor }. Si lo está leyendo, el envío de correo funciona.
admin-system-smtp-flash-saved-host-changed = Configuración de SMTP guardada. La conexión cambió (servidor, puerto, seguridad o verificación del certificado), así que la contraseña guardada no se trasladó y la excepción de certificado dada a otro servidor fue desactivada: escriba la contraseña de nuevo y marque "aceptar un certificado no válido" de nuevo solo si este servidor lo necesita.
admin-system-smtp-flash-stale = No se guardó nada: otra persona cambió la configuración de SMTP mientras este formulario estaba abierto. La página muestra ahora lo que está guardado — revíselo y guarde de nuevo.
