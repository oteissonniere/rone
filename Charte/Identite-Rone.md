# Identité visuelle — Rone

Première charte de marque pour Rone (*Rust One*), outil de décision System One en ligne de commande et console locale.

## Idée

**Rendre la décision lisible.** Rone relie une entrée, un modèle et une réponse structurée. La marque doit inspirer la précision et la maîtrise, sans reprendre les codes brillants ou abstraits associés aux produits d’IA génériques.

## Signature

- Nom : **rone**, en bas de casse.
- Descripteur : **console de décision pour System One**.
- Ton : direct, calme, précis ; préférer les noms concrets et les verbes d’action.
- Éviter les promesses d’autonomie, les superlatifs et les métaphores de magie.

## Logo

Le symbole associe un **R** géométrique à un nœud de décision. Le nœud rappelle qu’une réponse peut se ramifier en choix typés ; la jambe du R donne au signe une silhouette reconnaissable à petite taille. Le mot-symbole utilise une graisse forte, des formes simples et des lettres minuscules.

Fichiers maîtres : `rone-mark.svg` (symbole) et `rone-wordmark.svg` (signature horizontale). Le SVG est la source vectorielle à privilégier. Dans l’interface web, le même symbole est intégré en SVG inline pour que le binaire reste autonome.

**Zone de protection :** laisser autour du symbole un espace au moins égal au diamètre du nœud. **Taille minimale :** symbole 20 px ; signature complète 104 px de large. Ne pas incliner, déformer, ajouter de contour, changer les couleurs du signe ni placer la version sombre sur un fond sombre.

## Couleurs

| Nom | HEX | Usage |
|---|---|---|
| Encre forêt | `#172A24` | Logo, titres, texte principal, surfaces sombres |
| Ivoire brume | `#F3F4ED` | Fond principal de l’interface |
| Papier chaud | `#FFFEFA` | Surfaces et panneaux |
| Citron décision | `#D7F36B` | Accent de marque, action principale, repères de sélection |
| Sauge texte | `#66766E` | Texte secondaire et métadonnées |
| Ligne pierre | `#D9DED5` | Bordures et séparateurs |
| Corail alerte | `#A63D35` | Erreurs et avertissements uniquement |

L’accent citron apparaît en touches limitées. Le texte de premier plan reste en encre forêt pour garder une bonne lisibilité. Le corail est réservé aux états d’erreur. Ne pas ajouter de dégradés, de violet ou de couleurs décoratives concurrentes.

## Typographie

- Interface et titres : `Inter`, puis polices système sans empattement.
- Données, versions, noms de presets et valeurs techniques : `ui-monospace`, puis `SFMono-Regular`, `Menlo` ou la monospace système.
- Titres serrés, à graisse moyenne ou forte ; texte courant autour de 15 px ; métadonnées à 12 px minimum.
- Utiliser la casse phrase. Garder les noms d’options techniques (`base_url`, `min_confidence`) tels quels.

## Formes et composants

- Cartes : fond papier chaud, bordure fine, rayon 14 px ; pas de grosses ombres.
- Champs : fond blanc, bordure sauge claire, rayon 8 px.
- Boutons : rayon 9 px ; accent citron pour l’action principale, surface blanche pour les actions secondaires.
- Sélection active : encre forêt avec texte clair ; ne pas se fier à la couleur seule pour communiquer un état.
- Garder une grille régulière, des marges généreuses et des tables denses mais lisibles.
- Les contrôles restent utilisables au clavier, avec un anneau de focus très visible ; réduire les animations si l’utilisateur demande moins de mouvement.

## Application web

La console utilise un fond ivoire, une barre de marque simple, un titre éditorial et trois panneaux fonctionnels : profils, presets et banc de test. Les données techniques sont en monospace ; les actions et libellés sont en français. Le logo est en encre forêt avec le nœud citron. La mise en page se replie sur mobile ; les tables larges défilent horizontalement plutôt que d’écraser les valeurs.

## Fichiers

- `Identite-Rone.md` — référence de la charte.
- `rone-mark.svg` — symbole seul, version claire.
- `rone-wordmark.svg` — symbole et nom, version claire.
