pw-toggle-show = Show password
pw-toggle-hide = Hide password

admin-system-smtp-title = E-mail (SMTP) & self-service
admin-system-smtp-hint = Configure the SMTP server for password recovery, invites, welcome e-mails, and access notifications.
admin-system-smtp-no-master-key = Set RUSCKER_MASTER_KEY to store an encrypted SMTP password.
admin-system-smtp-enabled = Enable outbound e-mail (SMTP) and password recovery
admin-system-access-requests-enabled = Enable public access-request form
admin-system-smtp-host = SMTP host
admin-system-smtp-port = Port
admin-system-smtp-tls = Connection security
admin-system-smtp-tls-none = Unencrypted
admin-system-smtp-accept-invalid-certs = Accept an invalid server certificate (expired or issued for another name). The connection stays encrypted, but the server is not verified: use only for a relay inside your own network.
admin-system-smtp-from = Sender (From)
admin-system-smtp-username = Username
admin-system-smtp-password = Password
admin-system-smtp-password-ph = SMTP server password
admin-system-smtp-password-keep = Leave blank to keep current password
admin-system-smtp-clear-password = Clear stored password
admin-system-smtp-public-url = Public portal URL (for links in e-mails)
admin-system-smtp-welcome-notice = Additional welcome e-mail notice (e.g. 2FA instructions)
admin-system-smtp-welcome-notice-ph = Optional: shown below the apps list, username, and password.
admin-system-smtp-save = Save SMTP
admin-system-smtp-test = Send test e-mail
admin-system-smtp-test-to = Test recipient
admin-system-smtp-flash-saved = SMTP settings saved.
admin-system-smtp-flash-bad-url = Public portal URL missing or invalid: it is required to send e-mail (https://, or http:// on localhost, matching the base path).
admin-system-smtp-flash-bad-from = Invalid sender address. Use a plain address such as no-reply@example.org.
admin-system-smtp-flash-bad-port = Invalid SMTP port (use 1 to 65535).
admin-system-smtp-flash-no-key = RUSCKER_MASTER_KEY is not configured to encrypt the SMTP password.
admin-system-smtp-flash-test-ok = Test e-mail accepted by the SMTP server. Check that it arrives: accepted is not yet delivered.
admin-system-smtp-flash-test-fail = Failed to send test e-mail. Check host, port, TLS, and credentials.
admin-system-smtp-flash-disabled = Enable and save SMTP (host and sender) before sending a test.

admin-login-forgot-password = Forgot password
admin-login-request-access = Request access
forgot-title = Recover password
forgot-help = Enter your username or e-mail address to receive a reset link.
forgot-identifier-label = Username or e-mail
forgot-identifier-ph = username or you@example.org
forgot-submit = Send instructions
forgot-sent = If the account exists and has a valid e-mail address on file, instructions will arrive shortly.
forgot-error-empty = Enter your username or e-mail.
forgot-back-login = Back to sign in
reset-title = Reset password
reset-help = Choose a new password that meets the policy (min. 8 characters, uppercase, lowercase, digit, and symbol).
reset-invalid = This link is invalid or has expired. Request a new reset.
reset-done = Password updated successfully. You can now sign in with your new password.
reset-error-mismatch = The passwords do not match.
reset-error-weak = Password does not meet the policy (8+ chars, uppercase, lowercase, digit, symbol).
reset-password-label = New password
reset-password-ph = New password
reset-confirm-label = Confirm new password
reset-confirm-ph = Repeat new password
reset-submit = Save new password
mail-reset-subject = Password reset
mail-reset-body =
    Hello { $username },

    We received a request to reset your password. Use the link below (valid for { $minutes } minutes):
    { $link }

    If you did not request this change, you can ignore this e-mail.
mail-password-changed-subject = Your password was changed
mail-password-changed-body =
    Hello { $username },

    Your password has been changed. If you do not recognize this activity, contact an administrator immediately.
mail-welcome-expires = Use it soon: this first password stops working { $hours } hours after it was issued, and you will be asked to choose your own at the first sign-in.
mail-welcome-subject = Your portal account is ready
mail-welcome-no-apps = (No specific applications listed; sign in to the portal to view available items.)
mail-welcome-body =
    Hello,

    Your portal account ({ $portal_url }) has been created.

    Username: { $username }
    Initial password: { $password }

    Available applications:
    { $apps }

admin-nav-access-requests = Requests
req-access-title = Request access
req-access-help = Fill in your details and the groups or applications you need. An administrator will review your request.
req-access-help-auth = Enter the additional groups you need and a justification for review.
req-access-submitted = Request submitted. You will be notified once it has been reviewed.
req-access-err-username = Invalid username (use letters, digits, _, ., @, or - only).
req-access-err-email = Enter a valid e-mail address.
req-access-err-groups = Enter at least one requested group.
req-access-err-justification = Please provide a justification.
req-access-username = Desired username
req-access-fullname = Full name
req-access-fullname-ph = Optional
req-access-email = E-mail
req-access-setor = Department
req-access-setor-ph = Optional
req-access-groups = Requested groups / apps
req-access-groups-ph = Comma-separated (e.g. analytics, reports)
req-access-justification = Justification
req-access-justification-ph = Describe why you need access
req-access-submit = Submit request
mail-req-received-subject = Access request received
mail-req-received-body =
    Hello { $username },

    We received your portal access request. It is queued for review and you will be notified by e-mail once a decision is made.
mail-req-group-approved-subject = Additional access granted
mail-req-group-approved-body =
    Hello { $username },

    Your request for group access ({ $groups }) has been approved. Sign in to the portal:
    { $portal_url }
mail-req-rejected-subject = Update on your access request
mail-req-rejected-body =
    Hello { $username },

    Your access request was not approved at this time.
    Note: { $note }
admin-req-title = Access requests
admin-req-subtitle = Review new account and group-membership requests.
admin-req-kpi-pending = Pending
admin-req-kpi-total = Total
admin-req-empty = No access requests yet.
admin-req-col-user = Requester
admin-req-col-groups = Groups
admin-req-col-justification = Justification
admin-req-col-status = Status
admin-req-col-actions = Actions
admin-req-approve = Approve
admin-req-reject = Reject
admin-req-reject-note-ph = Reason (optional)
admin-req-flash-approved = Request approved and access granted.
admin-req-flash-rejected = Request rejected.
admin-req-flash-scope-groups = You can only approve groups within your own scope.
admin-req-flash-exists = An account with this username already exists.
admin-req-flash-email-exists = Another account already uses this e-mail address. Reject the request or change that account first.
admin-req-new-account-title = Account created — first password
admin-req-new-account-mailed = It was also put in the queue to be sent to the person by e-mail — queued is not yet delivered, so confirm with them that it arrived. This is the only time it is shown here; the account must choose a new password at the first sign-in.
admin-req-new-account-not-mailed = It was NOT sent by e-mail (e-mail is off, the request has no address, or the message could not be queued): hand it to the person yourself. This is the only time it is shown; the account must choose a new password at the first sign-in.
admin-req-new-account-username = Username
admin-req-new-account-password = First password
admin-req-new-account-expires = This first password stops working { $hours } hours from now if the account has not signed in.
admin-req-flash-stale = This request was already reviewed or the linked account no longer exists.
admin-req-status-pending = pending
admin-req-status-approved = approved
admin-req-status-rejected = rejected
admin-req-note-account-deleted = The account was deleted.
admin-req-note-account-gone = The account no longer exists.
admin-req-flash-gone = The account of this request no longer exists: the request was closed.
admin-req-view-pending = Waiting
admin-req-view-reviewed = Reviewed
admin-req-pager = Page { $page } of { $pages }
req-access-username-ph = first.last
req-access-email-ph = you@example.org
mail-smtp-test-subject = Portal e-mail test
mail-smtp-test-body = This is a test e-mail sent from the portal's administration (System), asked for by { $actor }. If you are reading it, outgoing e-mail works.
admin-system-smtp-flash-saved-host-changed = SMTP settings saved. The connection changed (server, port, security or certificate check), so the stored password was not carried over and a certificate exception given to another server was switched off: type the password again, and tick "accept an invalid certificate" again only if this server needs it.
admin-system-smtp-flash-stale = Nothing was saved: the SMTP settings were changed by someone else while this form was open. The page now shows what is stored — review it and save again.
