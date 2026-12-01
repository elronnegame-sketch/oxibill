# Oxibill — architecture et conventions

Stack : **Rust / Axum 0.8 / SQLx 0.8 (PostgreSQL) / Tera**. Rendu serveur (HTML), JS vanilla léger, aucune étape de build front.

## Arborescence

```
migrations/0001_init.sql   schéma complet (source de vérité) — ne pas modifier, ajouter 0002_xxx.sql si besoin
src/main.rs                démarrage, routeur, CLI (migrate, create-admin)
src/state.rs               AppState { db, cfg, tera, http }
src/auth.rs                sessions, Ctx, AuthUser, AdminUser, CSRF, hash/verify mot de passe, login_response/logout_response
src/theme.rs               moteur de thème, render(), /theme.css, filtres Tera
src/settings.rs            réglages JSON en base (get/set/merge, cache)
src/models.rs              structs partagées (User, Server, Product, Service, Invoice...)
src/cart.rs                Panier en session
src/crypto.rs              encrypt/decrypt (APP_KEY), random_password
src/modules/               trait Provisioner + proxmox / virtualizor / pterodactyl / featherpanel
src/ippool.rs              pools d'IP
src/provisioning.rs        cycle de vie des services (provision/suspend/unsuspend/terminate/load)
src/console.rs             relais WebSocket des consoles
src/billing/               facturation (quote_cart, checkout, mark_invoice_paid, apply_credit, cron, routes webhooks)
src/mail.rs                e-mails (SMTP + modèles)
src/site/                  site public + auth
src/client/                espace client
src/admin/                 administration (monté sous /admin)
templates/                 templates par défaut (layouts/, site/, auth/, client/, admin/, emails/, partials/)
themes/<nom>/templates/    surcharges d'un thème (même chemin relatif = remplace)
themes/_overrides/         surcharges créées depuis l'éditeur de templates de l'admin
static/css/app.css         design system ; static/js/app.js utilitaires
```

## Règles

- **Handlers** : `async fn h(State(state): State<AppState>, AuthUser(user, ctx): AuthUser, ...) -> AppResult<Response>`.
  Pour l'admin : `AdminUser(admin, ctx)`. Public : `ctx: Ctx`.
- **Rendu** : `theme::render(&state, &ctx, "client/services.html", c).await` — le contexte reçoit déjà
  `theme, site, currency, user, is_admin, csrf, flash, nav_pages, path, year, version`.
- **Formulaires** : toujours `<input type="hidden" name="_csrf" value="{{ csrf }}">`. Multipart : `action="...?_csrf={{ csrf }}"`.
  fetch() JSON : en-tête `X-CSRF-Token` (utiliser `OXI.post(url, data)` de app.js).
- **Après un POST** : `ctx.flash(&state, "success", "…").await;` puis `Redirect::to(...)` (PRG).
- **Requêtes SQL** : `sqlx::query_as::<_, T>("...")` / `sqlx::query(...)` dynamiques (PAS les macros `query!`, pas de DB à la compilation).
  Montants en `rust_decimal::Decimal`. Bind des montants : Decimal directement.
- **Templates** : héritent de `layouts/site.html`, `layouts/client.html` ou `layouts/admin.html` ;
  blocs `title`, `page_title` (client/admin), `content`, `head`, `scripts`.
  Classes CSS disponibles (voir app.css) : `card card-header card-footer`, `btn btn-primary|btn-ghost|btn-danger|btn-success|btn-warning|btn-sm|btn-lg|btn-block`,
  `table table-wrap`, `badge badge-{{ status | status_class }}` + `{{ status | status_label }}`, `grid grid-2|3|4|auto`, `form-grid field help check`,
  `page-header`, `stat stat-label stat-value`, `tabs [data-tabs] [data-tab] tab-panel`, `progress`, `kv`, `alert alert-*`, `empty`, `row row-between`, `muted`, `pagination`.
  Filtres Tera : `money`, `cycle_label`, `status_class`, `status_label`, `date_fr` (`date_fr(time=true)`), `filesize`.
  JS : `data-confirm="…"` sur un bouton de formulaire, `data-copy`, `data-reveal="#id"`, `OXI.post`, `OXI.toast`.
- **Textes** : interface en français.
- **Secrets de services** : mot de passe dans `services.credentials` chiffré via `crypto::encrypt(&state.cfg.app_key, pw)`
  sous la clé `"password_enc"` ; `username`, `panel_url`, etc. en clair.
- Chaque route d'une section est déclarée dans le `router()` de son fichier ; les `mod.rs` assemblent déjà tout.
