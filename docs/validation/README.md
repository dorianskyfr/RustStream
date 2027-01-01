# Kit de validation entre deux PC physiques

RustStream n'a **jamais été testé entre deux PC physiques** : tout ce qui est
prouvé aujourd'hui l'est en boucle locale, sur une seule machine (voir
PROGRESS.md et BENCHMARKS.md). Ce kit prépare le premier essai réel pour
qu'il soit exécutable en une session et que ses résultats soient
exploitables. Il ne contient que de la documentation et un script de
collecte : aucun code du produit n'est modifié.

## Contenu et ordre d'utilisation

1. [AUDIT-ETAT.md](AUDIT-ETAT.md) — à lire **avant** la session : l'état réel
   de chaque fonctionnalité (implémenté / compilé CI / testé unitairement /
   testé boucle locale / testé 2 PC) avec la preuve pour chacune, et les
   écarts constatés entre la documentation et le code.
2. [collect-session.ps1](collect-session.ps1) — à lancer sur **chaque** PC
   avant de démarrer : crée un dossier horodaté `session-AAAA-MM-JJ-HHMM\`
   avec `infos.txt` (machine, GPU, Windows, IP) et prépare la redirection
   des journaux vers `logs.txt`.
3. [PROCEDURE-DEUX-PC.md](PROCEDURE-DEUX-PC.md) — le déroulé pas à pas :
   binaires, pare-feu (UDP 47800 session, UDP 47801 découverte), appairage,
   scénarios en filaire puis en Wi-Fi, et le scénario dédié de validation du
   MFT NVIDIA sur le PC RTX 3070.
4. [GRILLE-RESULTATS.md](GRILLE-RESULTATS.md) — à remplir **pendant** la
   session : critères de réussite chiffrés définis à l'avance, mesures
   observées, verdicts, et les risques à surveiller en priorité (pare-feu et
   découverte, MTU QUIC sur Wi-Fi, horloges, curseur distant absent).

Règle d'or du kit : un résultat de boucle locale n'a pas la même valeur de
preuve qu'un résultat entre deux PC. La grille ne doit contenir que des
mesures de la session à deux PC (sauf son scénario 11, explicitement en
boucle locale sur le PC NVIDIA).

## Travail futur — ce qui reste à instrumenter dans le code

Aujourd'hui, la collecte repose sur les journaux `tracing` redirigés depuis
stderr et sur les statistiques affichées à l'écran. Pour un vrai export par
session, il reste à implémenter dans le produit (**travail futur, pas un
état actuel**) :

- Un **fichier JSON de résumé de session**, écrit à la fin de chaque session
  des deux côtés. Les données existent déjà en mémoire : `SessionStats`
  côté client (`crates/telemetry/src/lib.rs`, déjà `Serialize`) et
  `HostStats` côté hôte (`crates/core/src/host.rs`, mêmes champs, pas encore
  `Serialize`). Il manque l'écriture du fichier, son nommage horodaté et
  l'ajout des champs d'identification de session (pair, encodeur/décodeur
  réellement sélectionnés, résolution, cause de fin).
- Un **compteur de demandes d'image clé** dans les statistiques : le client
  envoie `ControlMessage::RequestKeyframe` et l'hôte l'applique, mais aucun
  des deux ne le compte ; la grille doit aujourd'hui les relever à la main
  dans les journaux.
- Une mesure du **temps d'affichage** (présentation Slint), absente de
  toutes les mesures actuelles (BENCHMARKS.md le signale déjà).

Ces trois points relèvent des phases 6-7 (profilage) de PROGRESS.md ; ils ne
bloquent pas le premier essai, ils le rendraient seulement plus précis.
