# Thèmes Oxibill

Un thème est un dossier de `themes/` qui **surcharge** tout ou partie des templates de `templates/`.
Oxibill charge d'abord `templates/**/*.html`, puis `themes/<thème actif>/templates/**/*.html`
(un fichier au même chemin relatif remplace l'original), puis `themes/_overrides/**` (modifications
faites depuis *Admin → Thème → Éditeur de templates*, toujours prioritaires).

## Créer un thème

```
themes/mon-theme/
├── theme.json                 # facultatif : métadonnées + réglages recommandés
└── templates/
    ├── site/home.html         # remplace templates/site/home.html
    └── layouts/site.html      # remplace le layout du site public
```

1. Créez le dossier `themes/mon-theme` (lettres, chiffres, `-`, `_` ; les noms commençant par `_` ou `.` sont ignorés).
2. Copiez dans `templates/` **uniquement** les fichiers à modifier, en gardant leur chemin relatif.
3. Activez le thème dans *Admin → Thème → Thèmes installés* (le moteur est rechargé à chaud ; en cas
   d'erreur de syntaxe le thème n'est pas activé et l'erreur est affichée).

### `theme.json`

```json
{
  "label": "Mon thème",
  "description": "Ce qu'il change.",
  "author": "Moi",
  "settings": { "mode": "light", "primary": "#7c3aed", "font": "Manrope", "font_url": "https://fonts.googleapis.com/…" }
}
```

`settings` contient des clés du réglage `theme` (couleurs, `radius`, `font`, `font_url`, `mode`, `layout`,
`navbar_style`, textes…). Elles sont proposées à l'activation (case « Appliquer ses couleurs ») et validées
comme dans l'éditeur.

## Règles à respecter

- Gardez les **blocs** des layouts : `title`, `head`, `content`, `scripts`, `page_title` (client/admin), `body`, `body_class`.
- Un layout de site doit étendre `layouts/base.html` (CSS, `/theme.css`, toasts, `app.js`, code personnalisé).
- Les couleurs passent par les variables CSS (`var(--primary)`, `--bg`, `--surface`, `--surface-2`, `--border`,
  `--text`, `--muted`, `--accent`, `--radius`, `--font`…) : ainsi l'éditeur de thème et l'aperçu en direct restent valables.
- Ajoutez `data-hero-title`, `data-hero-subtitle`, `data-hero-image`, `data-footer-text`, `data-brand-logo`
  sur les éléments correspondants pour que l'aperçu en direct mette à jour ces textes/images.
- Formulaires : toujours `<input type="hidden" name="_csrf" value="{{ csrf }}">`.
- CSS propre au thème : bloc `{% block head %}<style>…</style>{% endblock head %}` ou fichier dans `static/`.

## Variables disponibles

Toutes les pages reçoivent `theme`, `site`, `currency`, `user`, `is_admin`, `csrf`, `flash`, `nav_pages`, `path`,
`year`, `version`, `cart_count`. L'accueil (`site/home.html`) reçoit en plus `categories`
(`[{category, products, total}]`, chaque produit : `name, slug, description, features, from{amount,suffix}, orderable, out_of_stock`)
et `announcements` (`[{id, title, excerpt, body_html, created_at}]`).

Filtres Tera : `money(symbol=currency)`, `cycle_label`, `status_class`, `status_label`, `date_fr`, `filesize`.

## Exemples fournis

- **aurora** — clair ; surcharge `site/home.html` (hero animé en deux colonnes, chiffres clés).
- **neon** — sombre ; surcharge `layouts/site.html` (navbar flottante en pilule, pied de page en colonnes).
