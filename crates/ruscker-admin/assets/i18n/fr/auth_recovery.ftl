pw-toggle-show = Afficher le mot de passe
pw-toggle-hide = Masquer le mot de passe

admin-system-smtp-title = E-mail (SMTP) et libre-service
admin-system-smtp-hint = Configurez le serveur SMTP pour la récupération de mot de passe, les invitations, la bienvenue et les demandes d'accès.
admin-system-smtp-no-master-key = Définissez RUSCKER_MASTER_KEY pour enregistrer un mot de passe SMTP chiffré.
admin-system-smtp-enabled = Activer l'envoi d'e-mails (SMTP) et la récupération de mot de passe
admin-system-access-requests-enabled = Activer le formulaire public de demande d'accès
admin-system-smtp-host = Serveur SMTP
admin-system-smtp-port = Port
admin-system-smtp-tls = Type de connexion
admin-system-smtp-tls-none = Non chiffré
admin-system-smtp-accept-invalid-certs = Accepter un certificat de serveur non valide (expiré ou émis pour un autre nom). La connexion reste chiffrée, mais le serveur n’est pas vérifié : à utiliser uniquement pour un relais de votre propre réseau.
admin-system-smtp-from = Expéditeur
admin-system-smtp-username = Utilisateur
admin-system-smtp-password = Mot de passe
admin-system-smtp-password-ph = Mot de passe du serveur SMTP
admin-system-smtp-password-keep = Laisser vide pour conserver le mot de passe actuel
admin-system-smtp-clear-password = Supprimer le mot de passe enregistré
admin-system-smtp-public-url = URL publique du portail (pour les liens dans les e-mails)
admin-system-smtp-welcome-notice = Message supplémentaire dans l'e-mail de bienvenue (ex. : avis 2FA)
admin-system-smtp-welcome-notice-ph = Optionnel : affiché sous la liste des apps, l'identifiant et le mot de passe.
admin-system-smtp-save = Enregistrer SMTP
admin-system-smtp-test = Envoyer un e-mail de test
admin-system-smtp-test-to = Destinataire du test
admin-system-smtp-flash-saved = Paramètres SMTP enregistrés.
admin-system-smtp-flash-bad-url = URL publique du portail absente ou invalide : elle est obligatoire pour envoyer des e-mails (https://, ou http:// sur localhost, alignée sur base-path).
admin-system-smtp-flash-bad-from = Expéditeur invalide. Utilisez une adresse simple, par exemple no-reply@exemple.org.
admin-system-smtp-flash-bad-port = Port SMTP invalide (utilisez 1 à 65535).
admin-system-smtp-flash-no-key = RUSCKER_MASTER_KEY n'est pas configurée pour chiffrer le mot de passe SMTP.
admin-system-smtp-flash-test-ok = E-mail de test accepté par le serveur SMTP. Vérifiez qu’il arrive : accepté ne veut pas encore dire remis.
admin-system-smtp-flash-test-fail = Échec de l'envoi de l'e-mail de test. Vérifiez l'hôte, le port, le TLS et les identifiants.
admin-system-smtp-flash-disabled = Activez et enregistrez SMTP (hôte et expéditeur) avant d'envoyer un test.

admin-login-forgot-password = Mot de passe oublié
admin-login-request-access = Demander un accès
forgot-title = Récupérer le mot de passe
forgot-help = Saisissez votre identifiant ou adresse e-mail pour recevoir un lien de réinitialisation.
forgot-identifier-label = Identifiant ou e-mail
forgot-identifier-ph = identifiant ou vous@exemple.org
forgot-submit = Envoyer les instructions
forgot-sent = Si le compte existe et possède une adresse e-mail valide, les instructions seront envoyées sous peu.
forgot-error-empty = Saisissez votre identifiant ou e-mail.
forgot-back-login = Retour à la connexion
reset-title = Réinitialiser le mot de passe
reset-help = Choisissez un nouveau mot de passe conforme à la politique (min. 8 caractères, majuscule, minuscule, chiffre et symbole).
reset-invalid = Ce lien est invalide ou a expiré. Demandez une nouvelle réinitialisation.
reset-done = Mot de passe mis à jour avec succès. Vous pouvez maintenant vous connecter.
reset-error-mismatch = Les mots de passe ne correspondent pas.
reset-error-weak = Le mot de passe ne respecte pas la politique (8+ caractères, majuscule, minuscule, chiffre, symbole).
reset-password-label = Nouveau mot de passe
reset-password-ph = Nouveau mot de passe
reset-confirm-label = Confirmer le nouveau mot de passe
reset-confirm-ph = Répétez le nouveau mot de passe
reset-submit = Enregistrer le nouveau mot de passe
mail-reset-subject = Réinitialisation du mot de passe
mail-reset-body =
    Bonjour { $username },

    Nous avons reçu une demande de réinitialisation de votre mot de passe. Utilisez le lien ci-dessous (valable { $minutes } minutes) :
    { $link }

    Si vous n'êtes pas à l'origine de cette demande, ignorez cet e-mail.
mail-password-changed-subject = Votre mot de passe a été modifié
mail-password-changed-body =
    Bonjour { $username },

    Votre mot de passe a été modifié avec succès. Si vous n'êtes pas à l'origine de cette action, contactez un administrateur immédiatement.
mail-welcome-expires = Utilisez-le rapidement : ce premier mot de passe cesse de fonctionner { $hours } heures après son émission, et vous choisirez le vôtre à la première connexion.
mail-welcome-subject = Votre accès au portail est prêt
mail-welcome-no-apps = (Aucune application spécifique répertoriée ; connectez-vous au portail pour voir les éléments disponibles.)
mail-welcome-body =
    Bonjour,

    Votre compte sur le portail ({ $portal_url }) a été créé.

    Identifiant : { $username }
    Mot de passe initial : { $password }

    Applications disponibles :
    { $apps }

admin-nav-access-requests = Demandes
req-access-title = Demander un accès
req-access-help = Renseignez vos informations et les groupes ou applications souhaités. Un administrateur examinera votre demande.
req-access-help-auth = Indiquez les groupes supplémentaires souhaités et une justification.
req-access-submitted = Demande enregistrée. Vous serez informé dès qu'elle aura été examinée.
req-access-err-username = Nom d'utilisateur invalide (lettres, chiffres, _, ., @ ou - uniquement).
req-access-err-email = Saisissez une adresse e-mail valide.
req-access-err-groups = Indiquez au moins un groupe demandé.
req-access-err-justification = Veuillez fournir une justification.
req-access-username = Identifiant souhaité
req-access-fullname = Nom complet
req-access-fullname-ph = Optionnel
req-access-email = E-mail
req-access-setor = Service
req-access-setor-ph = Optionnel
req-access-groups = Groupes / Applications demandés
req-access-groups-ph = Séparés par des virgules (ex. : analytique, rapports)
req-access-justification = Justification
req-access-justification-ph = Décrivez pourquoi vous avez besoin de cet accès
req-access-submit = Envoyer la demande
mail-req-received-subject = Demande d'accès reçue
mail-req-received-body =
    Bonjour { $username },

    Nous avons bien reçu votre demande d'accès au portail. Elle est en cours d'examen et vous serez notifié par e-mail dès qu'une décision sera prise.
mail-req-group-approved-subject = Nouvel accès accordé
mail-req-group-approved-body =
    Bonjour { $username },

    Votre demande d'accès aux groupes ({ $groups }) a été approuvée. Connectez-vous au portail :
    { $portal_url }
mail-req-rejected-subject = Mise à jour de votre demande d'accès
mail-req-rejected-body =
    Bonjour { $username },

    Votre demande d'accès n'a pas été approuvée pour le moment.
    Remarque : { $note }
admin-req-title = Demandes d'accès
admin-req-subtitle = Examinez les demandes de nouveaux comptes et d'adhésion aux groupes.
admin-req-kpi-pending = En attente
admin-req-kpi-total = Total
admin-req-empty = Aucune demande d'accès pour le moment.
admin-req-col-user = Demandeur
admin-req-col-groups = Groupes
admin-req-col-justification = Justification
admin-req-col-status = Statut
admin-req-col-actions = Actions
admin-req-approve = Approuver
admin-req-reject = Refuser
admin-req-reject-note-ph = Motif (optionnel)
admin-req-flash-approved = Demande approuvée et accès accordé.
admin-req-flash-rejected = Demande refusée.
admin-req-flash-scope-groups = Vous ne pouvez approuver que des groupes dans votre périmètre.
admin-req-flash-exists = Un compte avec cet identifiant existe déjà.
admin-req-flash-email-exists = Un autre compte utilise déjà cette adresse e-mail. Rejetez la demande ou modifiez d’abord ce compte.
admin-req-new-account-title = Compte créé — premier mot de passe
admin-req-new-account-mailed = Il a aussi été mis en file d’attente pour être envoyé à la personne par e-mail — en file ne veut pas dire remis, vérifiez donc avec elle qu’il est arrivé. C’est la seule fois où il est affiché ici ; le compte devra choisir un nouveau mot de passe à la première connexion.
admin-req-new-account-not-mailed = Il n’a PAS été envoyé par e-mail (l’e-mail est désactivé, la demande n’a pas d’adresse ou le message n’a pas pu être mis en file) : remettez-le vous-même à la personne. C’est la seule fois où il est affiché ; le compte devra choisir un nouveau mot de passe à la première connexion.
admin-req-new-account-username = Identifiant
admin-req-new-account-password = Premier mot de passe
admin-req-new-account-expires = Ce premier mot de passe cesse de fonctionner dans { $hours } heures si le compte ne s’est pas connecté.
admin-req-flash-stale = Cette demande a déjà été traitée ou le compte lié n'existe plus.
admin-req-status-pending = en attente
admin-req-status-approved = approuvée
admin-req-status-rejected = refusée
admin-req-note-account-deleted = Le compte a été supprimé.
admin-req-note-account-gone = Le compte n’existe plus.
admin-req-flash-gone = Le compte de cette demande n’existe plus : la demande a été clôturée.
admin-req-view-pending = En attente
admin-req-view-reviewed = Traitées
admin-req-pager = Page { $page } sur { $pages }
req-access-username-ph = prenom.nom
req-access-email-ph = vous@exemple.org
mail-smtp-test-subject = Test de l’e-mail du portail
mail-smtp-test-body = Ceci est un e-mail de test envoyé depuis l’administration du portail (Système), à la demande de { $actor }. Si vous le lisez, l’envoi d’e-mails fonctionne.
admin-system-smtp-flash-saved-host-changed = Paramètres SMTP enregistrés. La connexion a changé (serveur, port, sécurité ou vérification du certificat), donc le mot de passe enregistré n’a pas été reporté et l’exception de certificat accordée à un autre serveur a été désactivée : saisissez de nouveau le mot de passe et ne cochez de nouveau « accepter un certificat invalide » que si ce serveur en a besoin.
admin-system-smtp-flash-stale = Rien n’a été enregistré : les paramètres SMTP ont été modifiés par quelqu’un d’autre pendant que ce formulaire était ouvert. La page affiche maintenant ce qui est enregistré — vérifiez et enregistrez de nouveau.
