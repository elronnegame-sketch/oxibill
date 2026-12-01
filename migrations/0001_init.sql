-- Oxibill — schéma initial
-- Montants : NUMERIC(12,2). Dates : TIMESTAMPTZ. Les IP sont stockées en TEXT (validées côté Rust avec ipnet).

CREATE TABLE users (
    id              BIGSERIAL PRIMARY KEY,
    email           TEXT NOT NULL UNIQUE,
    password_hash   TEXT NOT NULL,
    first_name      TEXT NOT NULL DEFAULT '',
    last_name       TEXT NOT NULL DEFAULT '',
    company         TEXT NOT NULL DEFAULT '',
    address         TEXT NOT NULL DEFAULT '',
    city            TEXT NOT NULL DEFAULT '',
    zip             TEXT NOT NULL DEFAULT '',
    country         TEXT NOT NULL DEFAULT 'FR',
    phone           TEXT NOT NULL DEFAULT '',
    vat_number      TEXT NOT NULL DEFAULT '',
    role            TEXT NOT NULL DEFAULT 'client',        -- client | admin
    credit          NUMERIC(12,2) NOT NULL DEFAULT 0,
    totp_secret     TEXT,
    email_verified  BOOLEAN NOT NULL DEFAULT FALSE,
    locked          BOOLEAN NOT NULL DEFAULT FALSE,
    language        TEXT NOT NULL DEFAULT 'fr',
    notes           TEXT NOT NULL DEFAULT '',              -- notes admin
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE sessions (
    id              TEXT PRIMARY KEY,
    user_id         BIGINT REFERENCES users(id) ON DELETE CASCADE,
    csrf            TEXT NOT NULL,
    pending_2fa     BOOLEAN NOT NULL DEFAULT FALSE,
    data            JSONB NOT NULL DEFAULT '{}'::jsonb,    -- panier, flash, etc.
    ip              TEXT NOT NULL DEFAULT '',
    user_agent      TEXT NOT NULL DEFAULT '',
    expires_at      TIMESTAMPTZ NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX sessions_user_idx ON sessions(user_id);

CREATE TABLE tokens (                                       -- reset mot de passe, vérif email
    token           TEXT PRIMARY KEY,
    user_id         BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    kind            TEXT NOT NULL,                         -- password_reset | email_verify
    expires_at      TIMESTAMPTZ NOT NULL
);

CREATE TABLE api_keys (
    id              BIGSERIAL PRIMARY KEY,
    user_id         BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name            TEXT NOT NULL,
    key_hash        TEXT NOT NULL UNIQUE,
    last_used_at    TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE settings (
    key             TEXT PRIMARY KEY,
    value           JSONB NOT NULL
);

-- Connexions aux panels / hyperviseurs
CREATE TABLE servers (
    id              BIGSERIAL PRIMARY KEY,
    name            TEXT NOT NULL,
    kind            TEXT NOT NULL,                         -- proxmox | virtualizor | pterodactyl | featherpanel
    hostname        TEXT NOT NULL,                         -- ex: pve.example.com
    port            INT NOT NULL DEFAULT 443,
    username        TEXT NOT NULL DEFAULT '',              -- proxmox: token id (user@pam!tok) ; virtualizor: api key
    secret          TEXT NOT NULL DEFAULT '',              -- proxmox: token secret ; virtualizor: api pass ; ptero/feather: application/admin key
    secret2         TEXT NOT NULL DEFAULT '',              -- ptero/feather: client API key (console/fichiers)
    verify_tls      BOOLEAN NOT NULL DEFAULT TRUE,
    config          JSONB NOT NULL DEFAULT '{}'::jsonb,    -- options propres au module
    max_services    INT,
    active          BOOLEAN NOT NULL DEFAULT TRUE,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Templates d'OS / eggs exposés aux clients (sélection admin parmi les templates distants)
CREATE TABLE os_templates (
    id              BIGSERIAL PRIMARY KEY,
    server_id       BIGINT NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
    name            TEXT NOT NULL,
    external_ref    TEXT NOT NULL,                         -- proxmox: vmid template ; virtualizor: osid ; ptero/feather: egg/spell id
    family          TEXT NOT NULL DEFAULT 'linux',         -- linux | windows | game | other
    config          JSONB NOT NULL DEFAULT '{}'::jsonb,    -- ex: docker_image, startup, nest_id
    visible         BOOLEAN NOT NULL DEFAULT TRUE,
    sort            INT NOT NULL DEFAULT 0
);

CREATE TABLE ip_pools (
    id              BIGSERIAL PRIMARY KEY,
    name            TEXT NOT NULL,
    server_id       BIGINT REFERENCES servers(id) ON DELETE SET NULL,
    family          INT NOT NULL DEFAULT 4,                -- 4 | 6
    cidr            TEXT NOT NULL,                         -- ex: 203.0.113.0/24
    gateway         TEXT NOT NULL DEFAULT '',
    dns             TEXT NOT NULL DEFAULT '1.1.1.1,8.8.8.8',
    vlan            INT,
    bridge          TEXT NOT NULL DEFAULT 'vmbr0',
    mac_prefix      TEXT NOT NULL DEFAULT '',
    notes           TEXT NOT NULL DEFAULT '',
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE categories (
    id              BIGSERIAL PRIMARY KEY,
    slug            TEXT NOT NULL UNIQUE,
    name            TEXT NOT NULL,
    description     TEXT NOT NULL DEFAULT '',
    icon            TEXT NOT NULL DEFAULT '',
    sort            INT NOT NULL DEFAULT 0,
    visible         BOOLEAN NOT NULL DEFAULT TRUE
);

CREATE TABLE products (
    id              BIGSERIAL PRIMARY KEY,
    category_id     BIGINT REFERENCES categories(id) ON DELETE SET NULL,
    slug            TEXT NOT NULL UNIQUE,
    name            TEXT NOT NULL,
    description     TEXT NOT NULL DEFAULT '',
    features        JSONB NOT NULL DEFAULT '[]'::jsonb,    -- liste de puces affichées sur la boutique
    module          TEXT NOT NULL DEFAULT 'none',          -- none | proxmox | virtualizor | pterodactyl | featherpanel
    server_id       BIGINT REFERENCES servers(id) ON DELETE SET NULL,
    module_config   JSONB NOT NULL DEFAULT '{}'::jsonb,    -- champs définis par Provisioner::product_fields()
    ip_pool_id      BIGINT REFERENCES ip_pools(id) ON DELETE SET NULL,
    ip_pool6_id     BIGINT REFERENCES ip_pools(id) ON DELETE SET NULL,
    ipv4_count      INT NOT NULL DEFAULT 0,
    ipv6_count      INT NOT NULL DEFAULT 0,
    stock           INT,                                   -- NULL = illimité
    setup_fee       NUMERIC(12,2) NOT NULL DEFAULT 0,
    allow_template_choice BOOLEAN NOT NULL DEFAULT TRUE,
    visible         BOOLEAN NOT NULL DEFAULT TRUE,
    sort            INT NOT NULL DEFAULT 0,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE product_prices (
    id              BIGSERIAL PRIMARY KEY,
    product_id      BIGINT NOT NULL REFERENCES products(id) ON DELETE CASCADE,
    cycle           TEXT NOT NULL,                         -- monthly | quarterly | semiannually | annually | biennially | onetime
    price           NUMERIC(12,2) NOT NULL,
    UNIQUE (product_id, cycle)
);

-- Options configurables (RAM en plus, IP en plus, localisation...)
CREATE TABLE product_options (
    id              BIGSERIAL PRIMARY KEY,
    product_id      BIGINT NOT NULL REFERENCES products(id) ON DELETE CASCADE,
    name            TEXT NOT NULL,
    key             TEXT NOT NULL,                         -- clé fusionnée dans module_config (ex: memory, cores, extra_ipv4)
    kind            TEXT NOT NULL DEFAULT 'select',        -- select | number | text | checkbox
    choices         JSONB NOT NULL DEFAULT '[]'::jsonb,    -- [{"label":"+2 Go","value":"2048","price":"3.00"}]
    unit_price      NUMERIC(12,2) NOT NULL DEFAULT 0,      -- pour kind=number : prix par unité / mois
    min_value       INT, max_value INT,
    required        BOOLEAN NOT NULL DEFAULT FALSE,
    sort            INT NOT NULL DEFAULT 0
);

CREATE TABLE coupons (
    id              BIGSERIAL PRIMARY KEY,
    code            TEXT NOT NULL UNIQUE,
    kind            TEXT NOT NULL DEFAULT 'percent',       -- percent | fixed
    value           NUMERIC(12,2) NOT NULL,
    recurring       BOOLEAN NOT NULL DEFAULT FALSE,
    max_uses        INT,
    uses            INT NOT NULL DEFAULT 0,
    product_ids     JSONB NOT NULL DEFAULT '[]'::jsonb,    -- vide = tous
    expires_at      TIMESTAMPTZ,
    active          BOOLEAN NOT NULL DEFAULT TRUE
);

CREATE TABLE orders (
    id              BIGSERIAL PRIMARY KEY,
    user_id         BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    status          TEXT NOT NULL DEFAULT 'pending',       -- pending | active | cancelled | fraud
    coupon_id       BIGINT REFERENCES coupons(id) ON DELETE SET NULL,
    total           NUMERIC(12,2) NOT NULL DEFAULT 0,
    ip              TEXT NOT NULL DEFAULT '',
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE services (
    id              BIGSERIAL PRIMARY KEY,
    user_id         BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    order_id        BIGINT REFERENCES orders(id) ON DELETE SET NULL,
    product_id      BIGINT REFERENCES products(id) ON DELETE SET NULL,
    server_id       BIGINT REFERENCES servers(id) ON DELETE SET NULL,
    status          TEXT NOT NULL DEFAULT 'pending',       -- pending | provisioning | active | suspended | terminated | cancelled | failed
    label           TEXT NOT NULL DEFAULT '',
    hostname        TEXT NOT NULL DEFAULT '',
    billing_cycle   TEXT NOT NULL DEFAULT 'monthly',
    price           NUMERIC(12,2) NOT NULL DEFAULT 0,      -- prix récurrent (options incluses, remise récurrente incluse)
    next_due        DATE,
    external_id     TEXT,                                  -- vmid, vpsid, server uuid...
    external_ref    TEXT,                                  -- info secondaire (node, identifier court ptero...)
    template_id     BIGINT REFERENCES os_templates(id) ON DELETE SET NULL,
    options         JSONB NOT NULL DEFAULT '{}'::jsonb,    -- options choisies {key: value}
    credentials     JSONB NOT NULL DEFAULT '{}'::jsonb,    -- {username, password, panel_url...}
    suspend_reason  TEXT NOT NULL DEFAULT '',
    last_error      TEXT NOT NULL DEFAULT '',
    cancel_requested BOOLEAN NOT NULL DEFAULT FALSE,
    cancel_reason   TEXT NOT NULL DEFAULT '',
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX services_user_idx ON services(user_id);
CREATE INDEX services_due_idx ON services(next_due);

CREATE TABLE ip_addresses (
    id              BIGSERIAL PRIMARY KEY,
    pool_id         BIGINT NOT NULL REFERENCES ip_pools(id) ON DELETE CASCADE,
    address         TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'free',          -- free | assigned | reserved
    service_id      BIGINT REFERENCES services(id) ON DELETE SET NULL,
    is_primary      BOOLEAN NOT NULL DEFAULT FALSE,
    mac             TEXT NOT NULL DEFAULT '',
    rdns            TEXT NOT NULL DEFAULT '',
    note            TEXT NOT NULL DEFAULT '',
    UNIQUE (pool_id, address)
);
CREATE INDEX ip_addresses_service_idx ON ip_addresses(service_id);

CREATE TABLE service_events (
    id              BIGSERIAL PRIMARY KEY,
    service_id      BIGINT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
    user_id         BIGINT REFERENCES users(id) ON DELETE SET NULL,
    action          TEXT NOT NULL,
    message         TEXT NOT NULL DEFAULT '',
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE invoices (
    id              BIGSERIAL PRIMARY KEY,
    user_id         BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    number          TEXT NOT NULL UNIQUE,
    status          TEXT NOT NULL DEFAULT 'unpaid',        -- draft | unpaid | paid | cancelled | refunded
    subtotal        NUMERIC(12,2) NOT NULL DEFAULT 0,
    tax_rate        NUMERIC(5,2) NOT NULL DEFAULT 0,
    tax             NUMERIC(12,2) NOT NULL DEFAULT 0,
    credit_applied  NUMERIC(12,2) NOT NULL DEFAULT 0,
    total           NUMERIC(12,2) NOT NULL DEFAULT 0,
    currency        TEXT NOT NULL DEFAULT 'EUR',
    due_date        DATE NOT NULL,
    paid_at         TIMESTAMPTZ,
    notes           TEXT NOT NULL DEFAULT '',
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX invoices_user_idx ON invoices(user_id);

CREATE TABLE invoice_items (
    id              BIGSERIAL PRIMARY KEY,
    invoice_id      BIGINT NOT NULL REFERENCES invoices(id) ON DELETE CASCADE,
    service_id      BIGINT REFERENCES services(id) ON DELETE SET NULL,
    kind            TEXT NOT NULL DEFAULT 'service',       -- service | setup | renewal | credit | discount | other
    description     TEXT NOT NULL,
    amount          NUMERIC(12,2) NOT NULL,
    period_start    DATE,
    period_end      DATE
);

CREATE TABLE transactions (
    id              BIGSERIAL PRIMARY KEY,
    user_id         BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    invoice_id      BIGINT REFERENCES invoices(id) ON DELETE SET NULL,
    gateway         TEXT NOT NULL,                         -- stripe | paypal | credit | manual | bank
    external_id     TEXT NOT NULL DEFAULT '',
    amount          NUMERIC(12,2) NOT NULL,
    currency        TEXT NOT NULL DEFAULT 'EUR',
    status          TEXT NOT NULL DEFAULT 'completed',     -- pending | completed | failed | refunded
    raw             JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX transactions_ext_idx ON transactions(gateway, external_id) WHERE external_id <> '';

CREATE TABLE tickets (
    id              BIGSERIAL PRIMARY KEY,
    user_id         BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    service_id      BIGINT REFERENCES services(id) ON DELETE SET NULL,
    subject         TEXT NOT NULL,
    department      TEXT NOT NULL DEFAULT 'support',
    priority        TEXT NOT NULL DEFAULT 'normal',        -- low | normal | high | urgent
    status          TEXT NOT NULL DEFAULT 'open',          -- open | answered | customer_reply | closed
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE ticket_messages (
    id              BIGSERIAL PRIMARY KEY,
    ticket_id       BIGINT NOT NULL REFERENCES tickets(id) ON DELETE CASCADE,
    user_id         BIGINT REFERENCES users(id) ON DELETE SET NULL,
    is_staff        BOOLEAN NOT NULL DEFAULT FALSE,
    body            TEXT NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE announcements (
    id              BIGSERIAL PRIMARY KEY,
    title           TEXT NOT NULL,
    body            TEXT NOT NULL,
    published       BOOLEAN NOT NULL DEFAULT TRUE,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Pages CMS du site public (éditables dans l'admin)
CREATE TABLE pages (
    id              BIGSERIAL PRIMARY KEY,
    slug            TEXT NOT NULL UNIQUE,
    title           TEXT NOT NULL,
    body            TEXT NOT NULL DEFAULT '',              -- HTML
    published       BOOLEAN NOT NULL DEFAULT TRUE,
    show_in_nav     BOOLEAN NOT NULL DEFAULT FALSE,
    sort            INT NOT NULL DEFAULT 0
);

CREATE TABLE email_templates (
    key             TEXT PRIMARY KEY,                      -- welcome | invoice_created | invoice_paid | service_active | service_suspended | password_reset | ticket_reply
    subject         TEXT NOT NULL,
    body            TEXT NOT NULL                          -- template Tera (HTML)
);

CREATE TABLE activity_log (
    id              BIGSERIAL PRIMARY KEY,
    user_id         BIGINT REFERENCES users(id) ON DELETE SET NULL,
    action          TEXT NOT NULL,
    details         JSONB NOT NULL DEFAULT '{}'::jsonb,
    ip              TEXT NOT NULL DEFAULT '',
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Paramètres par défaut
INSERT INTO settings (key, value) VALUES
 ('general', '{"site_name":"Oxibill","site_url":"http://localhost:8080","company_name":"Oxibill","company_address":"","support_email":"support@example.com","currency":"EUR","currency_symbol":"€","tax_rate":"20.00","invoice_prefix":"INV-","invoice_days_before":7,"suspend_after_days":3,"terminate_after_days":14,"allow_registration":true,"maintenance":false,"default_language":"fr"}'),
 ('theme', '{"name":"default","mode":"dark","allow_toggle":true,"primary":"#6366f1","primary_contrast":"#ffffff","accent":"#22d3ee","bg":"#0b0d12","surface":"#131722","surface2":"#1a1f2e","border":"#262c3d","text":"#e5e7eb","muted":"#9ca3af","success":"#22c55e","warning":"#f59e0b","danger":"#ef4444","light_bg":"#f6f7fb","light_surface":"#ffffff","light_surface2":"#f1f3f9","light_border":"#e2e5ee","light_text":"#111827","light_muted":"#6b7280","radius":"12px","font":"Inter","font_url":"https://fonts.googleapis.com/css2?family=Inter:wght@400;500;600;700&display=swap","logo_url":"","favicon_url":"","hero_title":"Hébergement haute performance","hero_subtitle":"VPS, serveurs de jeux et plus, déployés en quelques secondes.","hero_image":"","footer_text":"© Oxibill","layout":"sidebar","navbar_style":"glass","custom_css":"","custom_head":"","custom_js":"","show_announcements":true}'),
 ('payments', '{"stripe":{"enabled":false,"secret_key":"","publishable_key":"","webhook_secret":""},"paypal":{"enabled":false,"client_id":"","client_secret":"","sandbox":true},"bank":{"enabled":false,"instructions":""},"credit":{"enabled":true}}'),
 ('mail', '{"enabled":false,"host":"","port":587,"username":"","password":"","from":"noreply@example.com","from_name":"Oxibill","tls":"starttls"}');

INSERT INTO pages (slug, title, body, published, show_in_nav, sort) VALUES
 ('cgv', 'Conditions générales', '<p>À compléter depuis l''administration.</p>', TRUE, FALSE, 0),
 ('contact', 'Contact', '<p>Contactez-nous via le support.</p>', TRUE, TRUE, 1);
