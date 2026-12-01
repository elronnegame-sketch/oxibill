-- Oxibill — modèles d'e-mails par défaut (français) + tables auxiliaires de facturation.
--
-- Variables communes injectées automatiquement par mail::send_template :
--   site (réglages généraux : site_name, company_name, support_email...), app_url
-- Variables propres à chaque modèle : voir l'écran « Modèles d'e-mails » de l'administration.

-- Historique des mouvements de crédit (ajout de fonds, paiement par crédit, ajustements admin, remboursements).
CREATE TABLE IF NOT EXISTS credit_log (
    id              BIGSERIAL PRIMARY KEY,
    user_id         BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    amount          NUMERIC(12,2) NOT NULL,                 -- positif = ajout, négatif = utilisation
    balance_after   NUMERIC(12,2) NOT NULL,
    reason          TEXT NOT NULL DEFAULT '',
    invoice_id      BIGINT REFERENCES invoices(id) ON DELETE SET NULL,
    admin_id        BIGINT REFERENCES users(id) ON DELETE SET NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS credit_log_user_idx ON credit_log(user_id, created_at DESC);

-- Relances déjà envoyées (évite les doublons du cron) : kind = before | due | overdue
CREATE TABLE IF NOT EXISTS invoice_reminders (
    invoice_id      BIGINT NOT NULL REFERENCES invoices(id) ON DELETE CASCADE,
    kind            TEXT NOT NULL,
    sent_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (invoice_id, kind)
);

CREATE INDEX IF NOT EXISTS invoice_items_service_idx ON invoice_items(service_id);
CREATE INDEX IF NOT EXISTS invoice_items_invoice_idx ON invoice_items(invoice_id);
CREATE INDEX IF NOT EXISTS transactions_invoice_idx ON transactions(invoice_id);
CREATE INDEX IF NOT EXISTS invoices_status_due_idx ON invoices(status, due_date);

INSERT INTO email_templates (key, subject, body) VALUES
('welcome', $s$Bienvenue sur {{ site.site_name }}$s$, $b$<h1>Bienvenue {{ user.first_name | default(value="") }} !</h1>
<p>Votre compte <strong>{{ site.site_name }}</strong> a bien été créé avec l'adresse <strong>{{ user.email | default(value="") }}</strong>.</p>
<p>Depuis votre espace client, vous pouvez commander des services, suivre vos factures et contacter notre support.</p>
<p class="btn-wrap"><a class="btn" href="{{ app_url }}/client">Accéder à mon espace client</a></p>
<p>À très bientôt,<br>L'équipe {{ site.company_name | default(value=site.site_name) }}</p>$b$),

('email_verify', $s$Confirmez votre adresse e-mail$s$, $b$<h1>Confirmez votre adresse e-mail</h1>
<p>Bonjour {{ user.first_name | default(value="") }},</p>
<p>Merci de confirmer votre adresse e-mail en cliquant sur le bouton ci-dessous :</p>
<p class="btn-wrap"><a class="btn" href="{{ url | default(value=app_url) }}">Confirmer mon adresse</a></p>
<p class="muted">Si le bouton ne fonctionne pas, copiez ce lien dans votre navigateur :<br>{{ url | default(value="") }}</p>
<p class="muted">Si vous n'êtes pas à l'origine de cette inscription, ignorez simplement cet e-mail.</p>$b$),

('password_reset', $s$Réinitialisation de votre mot de passe$s$, $b$<h1>Réinitialisation du mot de passe</h1>
<p>Bonjour {{ user.first_name | default(value="") }},</p>
<p>Une demande de réinitialisation du mot de passe a été effectuée pour votre compte. Cliquez sur le bouton ci-dessous pour choisir un nouveau mot de passe :</p>
<p class="btn-wrap"><a class="btn" href="{{ url | default(value=app_url) }}">Choisir un nouveau mot de passe</a></p>
<p class="muted">Ce lien expire dans 1 heure. Si vous n'êtes pas à l'origine de cette demande, ignorez cet e-mail : votre mot de passe reste inchangé.</p>$b$),

('invoice_created', $s$Nouvelle facture {{ invoice.number }}$s$, $b$<h1>Nouvelle facture</h1>
<p>Bonjour {{ user.first_name | default(value="") }},</p>
<p>La facture <strong>{{ invoice.number }}</strong> d'un montant de <strong>{{ invoice.total_fmt }}</strong> a été émise. Elle est payable avant le <strong>{{ invoice.due_date_fmt }}</strong>.</p>
{% if items %}<table class="items">{% for it in items %}<tr><td>{{ it.description }}</td><td class="r">{{ it.amount_fmt }}</td></tr>{% endfor %}<tr class="total"><td>Total TTC</td><td class="r">{{ invoice.total_fmt }}</td></tr></table>{% endif %}
<p class="btn-wrap"><a class="btn" href="{{ url | default(value=app_url) }}">Voir et payer la facture</a></p>$b$),

('invoice_paid', $s$Paiement reçu — facture {{ invoice.number }}$s$, $b$<h1>Merci pour votre paiement</h1>
<p>Bonjour {{ user.first_name | default(value="") }},</p>
<p>Nous avons bien reçu le règlement de la facture <strong>{{ invoice.number }}</strong> pour un montant de <strong>{{ invoice.total_fmt }}</strong>.</p>
<p>Les services concernés sont activés ou prolongés automatiquement.</p>
<p class="btn-wrap"><a class="btn" href="{{ url | default(value=app_url) }}">Voir la facture</a></p>$b$),

('invoice_reminder', $s$Rappel : facture {{ invoice.number }} à régler{% if days and days > 0 %} sous {{ days }} jour{% if days > 1 %}s{% endif %}{% else %} aujourd'hui{% endif %}$s$, $b$<h1>Rappel de paiement</h1>
<p>Bonjour {{ user.first_name | default(value="") }},</p>
<p>La facture <strong>{{ invoice.number }}</strong> d'un montant de <strong>{{ invoice.balance_fmt | default(value=invoice.total_fmt) }}</strong> arrive à échéance le <strong>{{ invoice.due_date_fmt }}</strong>.</p>
<p>Pour éviter toute interruption de vos services, merci de procéder au règlement.</p>
<p class="btn-wrap"><a class="btn" href="{{ url | default(value=app_url) }}">Payer la facture</a></p>$b$),

('invoice_overdue', $s$Facture {{ invoice.number }} en retard de paiement$s$, $b$<h1>Facture en retard</h1>
<p>Bonjour {{ user.first_name | default(value="") }},</p>
<p>Sauf erreur de notre part, la facture <strong>{{ invoice.number }}</strong> d'un montant de <strong>{{ invoice.balance_fmt | default(value=invoice.total_fmt) }}</strong>, échue le <strong>{{ invoice.due_date_fmt }}</strong>, reste impayée.</p>
{% if suspend_date %}<p class="warn">Sans règlement de votre part, les services concernés seront suspendus le <strong>{{ suspend_date }}</strong>.</p>{% endif %}
<p class="btn-wrap"><a class="btn" href="{{ url | default(value=app_url) }}">Régler maintenant</a></p>
<p class="muted">Si vous avez déjà effectué le paiement, merci de ne pas tenir compte de ce message.</p>$b$),

('service_active', $s$Votre service {{ service_name | default(value="votre service") }} est prêt$s$, $b$<h1>Votre service est en ligne</h1>
<p>Bonjour {{ user.first_name | default(value="") }},</p>
<p>Votre service <strong>{{ service_name | default(value="votre service") }}</strong>{% if service.hostname %} ({{ service.hostname }}){% endif %} est maintenant actif. Voici vos informations d'accès :</p>
<table class="items">
{% if ip %}<tr><td>Adresse IP</td><td class="r mono">{{ ip }}</td></tr>{% endif %}
{% if username %}<tr><td>Utilisateur</td><td class="r mono">{{ username }}</td></tr>{% endif %}
{% if password %}<tr><td>Mot de passe</td><td class="r mono">{{ password }}</td></tr>{% endif %}
{% if panel_url %}<tr><td>Panel</td><td class="r"><a href="{{ panel_url }}">{{ panel_url }}</a></td></tr>{% endif %}
</table>
<p class="muted">Par sécurité, nous vous recommandons de changer ce mot de passe dès votre première connexion.</p>
<p class="btn-wrap"><a class="btn" href="{{ url | default(value=app_url ~ '/client/services') }}">Gérer mon service</a></p>$b$),

('service_suspended', $s$Service {{ service_name | default(value="votre service") }} suspendu$s$, $b$<h1>Service suspendu</h1>
<p>Bonjour {{ user.first_name | default(value="") }},</p>
<p>Votre service <strong>{{ service_name | default(value="votre service") }}</strong> a été suspendu.</p>
{% if reason %}<p>Motif : <strong>{{ reason }}</strong></p>{% endif %}
<p>Si la suspension est liée à une facture impayée, le service sera réactivé automatiquement dès réception du paiement.</p>
<p class="btn-wrap"><a class="btn" href="{{ app_url }}/client/invoices">Voir mes factures</a></p>$b$),

('service_unsuspended', $s$Service {{ service_name | default(value="votre service") }} réactivé$s$, $b$<h1>Service réactivé</h1>
<p>Bonjour {{ user.first_name | default(value="") }},</p>
<p>Bonne nouvelle : votre service <strong>{{ service_name | default(value="votre service") }}</strong> est de nouveau actif.</p>
<p class="btn-wrap"><a class="btn" href="{{ url | default(value=app_url ~ '/client/services') }}">Accéder au service</a></p>$b$),

('service_terminated', $s$Service {{ service_name | default(value="votre service") }} résilié$s$, $b$<h1>Service résilié</h1>
<p>Bonjour {{ user.first_name | default(value="") }},</p>
<p>Votre service <strong>{{ service_name | default(value="votre service") }}</strong> a été résilié et ses données ont été supprimées.</p>
{% if reason %}<p>Motif : {{ reason }}</p>{% endif %}
<p>Merci de votre confiance. Vous pouvez commander un nouveau service à tout moment.</p>
<p class="btn-wrap"><a class="btn" href="{{ app_url }}/store">Voir nos offres</a></p>$b$),

('ticket_reply', $s$[Ticket #{{ ticket.id }}] {{ ticket.subject }}$s$, $b$<h1>Nouvelle réponse à votre ticket</h1>
<p>Bonjour {{ user.first_name | default(value="") }},</p>
<p>Notre équipe a répondu à votre ticket <strong>#{{ ticket.id }} — {{ ticket.subject }}</strong> :</p>
<blockquote>{{ message | default(value="") | escape | linebreaksbr | safe }}</blockquote>
<p class="btn-wrap"><a class="btn" href="{{ url | default(value=app_url ~ '/client/tickets/' ~ ticket.id) }}">Répondre</a></p>$b$),

('credit_added', $s$Crédit ajouté à votre compte$s$, $b$<h1>Crédit ajouté</h1>
<p>Bonjour {{ user.first_name | default(value="") }},</p>
<p>Un crédit de <strong>{{ amount_fmt }}</strong> a été ajouté à votre compte{% if reason %} ({{ reason }}){% endif %}.</p>
<p>Votre nouveau solde est de <strong>{{ balance_fmt }}</strong>. Il sera utilisable pour régler vos prochaines factures.</p>
<p class="btn-wrap"><a class="btn" href="{{ app_url }}/client/credit">Voir mon crédit</a></p>$b$)
ON CONFLICT (key) DO NOTHING;
