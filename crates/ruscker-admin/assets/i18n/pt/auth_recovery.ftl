pw-toggle-show = Mostrar senha
pw-toggle-hide = Ocultar senha

admin-system-smtp-title = E-mail (SMTP) e autoatendimento
admin-system-smtp-hint = Configure o servidor SMTP para recuperação de senha, convites, boas-vindas e notificações de acesso.
admin-system-smtp-no-master-key = Defina RUSCKER_MASTER_KEY para salvar uma senha SMTP criptografada.
admin-system-smtp-enabled = Habilitar envio de e-mails (SMTP) e recuperação de senha
admin-system-access-requests-enabled = Habilitar formulário público de solicitação de acesso
admin-system-smtp-host = Servidor SMTP
admin-system-smtp-port = Porta
admin-system-smtp-tls = Tipo de conexão
admin-system-smtp-tls-none = Sem criptografia
admin-system-smtp-from = Remetente
admin-system-smtp-username = Usuário
admin-system-smtp-password = Senha
admin-system-smtp-password-ph = Senha do servidor SMTP
admin-system-smtp-password-keep = Deixe em branco para manter a senha atual
admin-system-smtp-clear-password = Remover senha salva
admin-system-smtp-public-url = URL pública do portal (para links nos e-mails)
admin-system-smtp-welcome-notice = Mensagem adicional no e-mail de boas-vindas (ex.: aviso de 2FA)
admin-system-smtp-welcome-notice-ph = Opcional: exibida abaixo da lista de apps, usuário e senha.
admin-system-smtp-save = Salvar SMTP
admin-system-smtp-test = Enviar e-mail de teste
admin-system-smtp-test-to = Destinatário do teste
admin-system-smtp-flash-saved = Configurações de SMTP salvas.
admin-system-smtp-flash-bad-url = URL pública inválida (use https:// ou http:// em localhost, alinhada ao base-path).
admin-system-smtp-flash-bad-port = Porta SMTP inválida (use 1 a 65535).
admin-system-smtp-flash-no-key = RUSCKER_MASTER_KEY não configurada para criptografar a senha SMTP.
admin-system-smtp-flash-test-ok = E-mail de teste enviado com sucesso.
admin-system-smtp-flash-test-fail = Falha ao enviar e-mail de teste. Verifique host, porta, TLS e credenciais.
admin-system-smtp-flash-disabled = Habilite e salve o SMTP (host e remetente) antes de enviar um teste.

admin-login-forgot-password = Esqueci minha senha
admin-login-request-access = Solicitar acesso
forgot-title = Recuperar senha
forgot-help = Informe seu usuário ou e-mail para receber o link de redefinição.
forgot-identifier-label = Usuário ou e-mail
forgot-identifier-ph = nome.usuario ou voce@exemplo.org
forgot-submit = Enviar instruções
forgot-sent = Se a conta existir e possuir um e-mail válido cadastrado, enviaremos as instruções em instantes.
forgot-error-empty = Informe seu usuário ou e-mail.
forgot-back-login = Voltar ao login
reset-title = Redefinir senha
reset-help = Defina uma nova senha que atenda à política de segurança (mín. 8 caracteres, maiúscula, minúscula, número e símbolo).
reset-invalid = Este link é inválido ou expirou. Solicite uma nova redefinição.
reset-done = Senha redefinida com sucesso. Você já pode entrar com a nova senha.
reset-error-mismatch = As senhas informadas não conferem.
reset-error-weak = A senha não atende à política mínima (8+ caracteres, maiúscula, minúscula, número e símbolo).
reset-password-label = Nova senha
reset-password-ph = Nova senha
reset-confirm-label = Confirmar nova senha
reset-confirm-ph = Repita a nova senha
reset-submit = Salvar nova senha
mail-reset-subject = Redefinição de senha
mail-reset-body =
    Olá { $username },

    Recebemos uma solicitação para redefinir sua senha. Use o link abaixo (válido por { $minutes } minutos):
    { $link }

    Se você não solicitou esta alteração, ignore este e-mail.
mail-password-changed-subject = Sua senha foi alterada
mail-password-changed-body =
    Olá { $username },

    Sua senha foi alterada com sucesso. Caso não reconheça esta ação, procure o administrador imediatamente.
mail-welcome-subject = Acesso liberado ao portal
mail-welcome-no-apps = (Nenhum aplicativo específico listado; acesse o portal para visualizar os itens disponíveis.)
mail-welcome-body =
    Olá,

    Seu acesso ao portal ({ $portal_url }) foi criado.

    Usuário: { $username }
    Senha inicial: { $password }

    Aplicações disponíveis:
    { $apps }

admin-nav-access-requests = Solicitações
req-access-title = Solicitar acesso
req-access-help = Preencha seus dados e informe os grupos ou aplicações desejados. Um administrador analisará sua solicitação.
req-access-help-auth = Informe os grupos adicionais desejados e uma justificativa para análise.
req-access-submitted = Solicitação registrada com sucesso. Você receberá um retorno assim que ela for analisada.
req-access-err-username = Nome de usuário inválido (use apenas letras, números, _, ., @ ou -).
req-access-err-email = Informe um endereço de e-mail válido.
req-access-err-groups = Informe ao menos um grupo desejado.
req-access-err-justification = Informe uma justificativa para o pedido.
req-access-username = Usuário desejado
req-access-fullname = Nome completo
req-access-fullname-ph = Opcional
req-access-email = E-mail
req-access-setor = Setor / Área
req-access-setor-ph = Opcional
req-access-groups = Grupos / Aplicações desejados
req-access-groups-ph = Separados por vírgula (ex.: analise, relatorios)
req-access-justification = Justificativa
req-access-justification-ph = Descreva o motivo do acesso
req-access-submit = Enviar solicitação
mail-req-received-subject = Solicitação de acesso recebida
mail-req-received-body =
    Olá { $username },

    Recebemos sua solicitação de acesso ao portal. Ela foi encaminhada para análise e você será notificado por e-mail assim que houver uma decisão.
mail-req-group-approved-subject = Novo acesso liberado
mail-req-group-approved-body =
    Olá { $username },

    Sua solicitação de acesso aos grupos ({ $groups }) foi aprovada. Acesse o portal:
    { $portal_url }
mail-req-rejected-subject = Atualização sobre sua solicitação de acesso
mail-req-rejected-body =
    Olá { $username },

    Sua solicitação de acesso não foi aprovada neste momento.
    Observação: { $note }
admin-req-title = Solicitações de acesso
admin-req-subtitle = Analise pedidos de novas contas e de inclusão em grupos.
admin-req-kpi-pending = Pendentes
admin-req-kpi-total = Total
admin-req-empty = Nenhuma solicitação de acesso registrada.
admin-req-col-user = Solicitante
admin-req-col-groups = Grupos
admin-req-col-justification = Justificativa
admin-req-col-status = Status
admin-req-col-actions = Ações
admin-req-approve = Aprovar
admin-req-reject = Recusar
admin-req-reject-note-ph = Motivo (opcional)
admin-req-flash-approved = Solicitação aprovada e acesso liberado.
admin-req-flash-rejected = Solicitação recusada.
admin-req-flash-scope-groups = Você só pode aprovar grupos dentro do seu escopo.
admin-req-flash-exists = Já existe uma conta com este nome de usuário.
admin-req-flash-stale = Esta solicitação já foi analisada ou a conta vinculada não existe mais.
