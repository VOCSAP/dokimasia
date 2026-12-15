# CLAUDE.md

Ce fichier guide les agents qui travaillent dans ce dépôt.

## État du projet

dokimasia est un outil en ligne de commande qui rend déterministes et peu
coûteuses en contexte quatre opérations de vérification menées par des agents
de code : gate isolé dans un clone jetable, batterie de mutants sur miroir,
sélection des tests touchés par un changement, lecture de la CI.

Le code est un paquet Rust unique (bibliothèque et binaire) qui fournit les
commandes `lot`, `gate`, `mutate`, `mirror`, `affected`, `ci`, `doctor` et `schema`, avec
le plugin Claude Code sous `plugin/`. Le plugin n'est empaqueté que pour Windows
x64 (`scripts/package-plugin.sh`).

La suite complète passe par `dokimasia gate` (config : `dokimasia.toml`) : elle
tourne dans un clone jetable et ses quatre étapes sont celles ci-dessous. Le
`pin` du fichier est une égalité stricte avec la version du binaire : un
changement de version du CLI demande de le mettre à jour.

Les commandes ciblées restent pour les developers, à lancer avec un `TEMP`,
`TMP`, `TMPDIR` et un `CARGO_TARGET_DIR` jetables (les tests ne suppriment
jamais leurs dossiers) :

```sh
cargo +1.100.1 build --examples
cargo +1.100.1 test
cargo +1.100.1 clippy --all-targets -- -D warnings
cargo +1.100.1 fmt --check
```

## Agent skills
<!-- setup-matt-pocock-skills: 1.3.1 -->

### Issue tracker

Issues live as cards on the shared team roadmap (`roadmap_*` MCP tools), not in GitHub Issues. See `docs/agents/issue-tracker.md`.

### Triage labels

Default five roles, carried by the card's `triage` field. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: `GLOSSARY.md` and `docs/adr/` at the repo root. See `docs/agents/domain.md`.

<!-- project-bootstrap:traceability visibility=public -->
## Traçabilité (dépôt public)

Tout ce qui est commité, poussé, commenté ou documenté ici est lisible, indexé
et archivé par des tiers, y compris après suppression.

- **Anonymisation** : aucun nom de personne, pseudo, adresse mail, nom de
  machine, IP ou hôte interne, chemin absolu contenant un nom d'utilisateur, nom
  d'outil ou de service privé, identifiant de mémoire, de carte, de spec ou de
  session. La règle vaut pour le code, les commentaires, les messages de commit,
  les docs, les fixtures et les captures. Exemples génériques à la place :
  `example.com`, `/path/to/project`, `user@example.com`. Exception : les textes
  de licence upstream sous `scripts/licenses/` sont des avis de copyright légaux
  d'auteurs tiers publics, versionnés tels quels, et ne violent pas cette règle.
- **Messages de commit** : le changement et sa raison, en termes du projet.
  Une issue ou une PR publique de ce dépôt peut être citée ; une session, un
  agent, un outil interne ou un tracker privé, jamais.
- **Identité git** : les commits portent l'adresse noreply de l'hébergeur
  configurée dans le dépôt, jamais une adresse personnelle.
- **Artefacts de développement hors git** : plans, notes de session, specs de
  travail, brouillons, sorties de sous-agents, payloads JSON, journaux, captures,
  `.scratch/`. Les exclure par `.git/info/exclude`, qui reste local, plutôt que
  par `.gitignore`, qui publie la liste de l'outillage. Restent versionnés : le
  code, les tests, la doc utilisateur et les ADR rédigés sans référence interne.
- **Consignes propres au poste** : dans `CLAUDE.local.md`, non versionné. Ce
  fichier-ci est public et suit les règles ci-dessus.
- **Avant chaque push** : relire `git diff --cached` à la recherche de noms,
  chemins et hôtes ; `gitleaks` sur la plage poussée.
<!-- /project-bootstrap:traceability -->

<!-- project-bootstrap:doc-languages primary=en translations=none -->
## Langue de la documentation

La documentation produit s'écrit en **anglais** : `README.md`, `CHANGELOG.md`
et les guides d'installation, d'usage et de configuration sous `docs/`. Un
document produit rédigé dans une autre langue se traduit avant d'être commité.

Hors périmètre : ce fichier, `docs/agents/`, les ADR, le code, ses commentaires
et les messages de commit.
<!-- /project-bootstrap:doc-languages -->
