# AGENTS

Guides for AI assistants (and humans) working in this repository.

## What this project is
Rone ("Rust One") : CLI Rust qui rend les modèles de décision System One
(Clef, Laya, Jev…) utilisables en ligne de commande. Le binaire `rone`
parle à un endpoint `/v1/systemone` compatible (LM Studio, mock local…).

## Carte du dépôt
- `src/lib.rs` — API publique **sans HTTP** : parsing/validation presets,
  build_request, extraction de réponses, rendu (tables, latences).
- `src/config.rs` — profiles serveur (`base_url`, `model`, `min_confidence`,
  `api_key` (lit ou `env:VAR`), `timeout`) ; recherche de la config :
  `--config` > `$RONE_CONFIG` > `./rone.toml` > `~/.config/rone/rone.toml`
  (> XDG).
- `src/main.rs` — clap : sous-commandes `ask`, `batch`, `eval`, `models`,
  `mcp`, `serve`, `upgrade` ; `serve` lit `RONE_SERVE_HOST`/`RONE_SERVE_PORT`
  (et `RONE_SERVE_TOKEN`).
- `src/mcp.rs` — MCP server (tools `list_presets`, `list_profiles`, `ask`,
  `batch`) : transport stdio (`rone mcp`) et Streamable HTTP (`rone serve`,
  `POST /mcp`) partagent le même handler `handle()`.
- `src/serve.rs` — console web embarquée (`rone serve`) : dashboard,
  éditeur de presets/profiles, lab de test ; API JSON (
  `/api/state`, `/api/profiles`, `/api/presets`, `/api/test`, accès
  non-loopback protégé par token) + endpoint MCP `POST /mcp` ; écritures dans
  le site config utilisateur uniquement.
- `src/console/` — assets de la console, embarqués dans le binaire via
  `include_str!` (`index.html`, `style.css`, `app.js`, `format.js`) et testés
  (`format.test.js`, node:test). Assemblage : marqueurs `__RONE_CSS__` /
  `__RONE_FORMAT__` / `__RONE_JS__` dans `index.html`, remplacés au démarrage
  dans `serve.rs`. Script classique : les fonctions appelées par les `onclick`
  générés par `app.js` restent globales.
- `Dockerfile` / `docker-compose.yml` — image multi-arch (rust builder →
  debian slim, user uid 1000) exposant dashboard + `/mcp` sur 8123 ;
  `RONE_SERVE_TOKEN` obligatoire (bind 0.0.0.0) ; volume
  `${RONE_CONFIG_DIR:-$HOME/.config/rone}` monté dans `/home/rone/.config/rone`.
- `src/mock.rs` / `src/bin/mock_server.rs` — mock axum déterministe de
  `/v1/systemone` (port 8123 par défaut, `RONE_MOCK_PORT`).
- `presets/*.toml` — 6 presets livrés (triage, sentiment, intent, severity,
  escalation, compliance). Ordre de résolution : cwd → user config →
  dir exécutable.
- `examples/`, `tests/` — tests d'intégration tournent contre le mock.
- `scripts/` — `install.sh`, `release.sh [triple]`,
  `render_formula.rb`, `update_tap.sh` (PUT Contents API), `upload_bottles.rb`
  (GHCR bottles).
- `homebrew/rone.rb.tpl` — formule avec placeholders + `__BOTTLE_BLOCK__`.
- `specs/` — specs locales, **non versionnées** (cf. `.gitignore`).

## Commandes
- `cargo check / test / clippy --all-targets`
- `cargo run --bin mock_server` (+ `RONE_MOCK_PORT=<n>`)
- `cargo run -- serve` — console web embarquée (écritures dans le site
  config utilisateur uniquement, jamais dans le repo)
- Console JS : `npx --yes @biomejs/biome@2.6.12 lint src/console/*.js
  --error-on-warnings` (Biome épinglé, linter seul) + `node --test
  src/console/format.test.js` (formateurs purs + script assemblé) — job
  `console-js` de ci.yml.
- `docker compose up -d --build` (+ `RONE_SERVE_TOKEN` exporté) — même console
  + MCP HTTP en conteneur ; smoke docker aussi en CI (job `docker` de ci.yml)
  et image GHCR multi-arch poussée par release.yml
- Tests intégration (`tests/`) = serveurs épinglez-leur sur le mock ;
  les assertions PINNENT des valeurs exactes (probabilités, JSON) :
  si on change un comportement attendu, on met les tests à jour EN MÊME TEMPS.
- Release : bump `version` dans Cargo.toml + entrée CHANGELOG.md → tag
  `vX.Y.Z` pushé → workflow release.yml (bottles GHCR macos, gardefou
  TAP_GITHUB_TOKEN) → tap oteissonniere/homebrew-rone.
- Changelog : chaque entrée = `## [x.y.z] - date`, puis 1-2 phrases d'intro
  lisibles (c'est le corps de la release GitHub, style Immich), puis les
  puces `### Added / Fixed / Changed`. `release.yml` n'extrait que la
  section de la version (intro + puces) comme corps de release — ni header
  statique ni titre de version (la feed affiche déjà titre + date). Le
  header du fichier reste minimal (`# Changelog` seulement).

## Conventions à respecter
- `anyhow` pour les erreurs ; `serde` derive partout.
- Documentation rustdoc (`///`, `//!`) sur tout élément public : c'est le
  contrat lu par les utilisateurs de la lib.
- Sortie colorée : jamais sur non-TTY ; honorer `NO_COLOR` (module color).
- Codes retour : `2` = erreur d'usage, `3` = min_confidence non atteint,
  `4` = au moins une entrée de batch a échoué **avec `--continue-on-error`**
  (sans ce drapeau, un échec interrompt le run et sort en `1` ; un cas eval
  en échec sort aussi en `1`), `5` = accuracy sous `--min-accuracy` (eval
  uniquement, après affichage du rapport). Le `4` prime sur le `3` : un échec
  passe avant la confiance basse.
- Pas de nouvelle dépendance non justifiée ; `axum 0.8` et `reqwest/rustls`
  sont déjà là (pas d'OpenSSL).
- Ne PAS committer secrets ni fichiers locaux (`rone.toml`, `specs/` ignorés).

## Règles de collaboration
- Ne jamais pousser sans validation explicite de l'utilisateur.
- Un PR = une préoccupation ; commits atomiques, messages explicatifs.
