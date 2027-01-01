# Procédure — premier essai entre deux PC physiques

Objectif : exécuter en **une session d'environ 45 à 60 minutes** le premier
test de RustStream entre deux PC physiques, et en rapporter des résultats
remplis dans [GRILLE-RESULTATS.md](GRILLE-RESULTATS.md). Tout ce qui est
mesuré ici sera du « testé 2 PC » ; rien de cette session ne doit être mélangé
avec les résultats de boucle locale de BENCHMARKS.md.

## 0. Prérequis

- 2 PC sous Windows 10/11 x64, sur le **même réseau local** : d'abord reliés
  en filaire au même routeur/box, puis le client en Wi-Fi pour le dernier
  scénario.
- Le même build release des deux côtés (même commit) : le protocole est en
  version 2 (ALPN `ruststream/2`) et rejette un pair incompatible.
- Un câble Ethernet pour le client (première partie), un chronomètre ou le
  script de collecte pour horodater les étapes.
- Sur chaque PC, le script [collect-session.ps1](collect-session.ps1) lancé
  avant la session (voir §2).

### Obtenir les binaires

Sur un des PC (Rust stable ≥ 1.88 et Visual Studio Build Tools, charge
« Développement Desktop en C++ », voir README.md) :

```powershell
git clone https://github.com/dorianskyfr/RustStream.git
cd RustStream
cargo build --release
```

Binaires produits : `target\release\ruststream.exe` (application) et
`target\release\ruststream-cli.exe` (CLI). Copier **les deux** sur l'autre PC
(clé USB ou partage local) dans un dossier simple, par exemple
`C:\RustStream\`. Noter le commit utilisé (`git rev-parse --short HEAD`) dans
la grille : les deux PC doivent annoncer le même.

Alternative sans compilation locale : l'artefact de développement
`ruststream-dev-windows-x64` téléchargeable depuis le dernier run GitHub
Actions du dépôt (ce n'est pas un installateur, juste les deux `.exe`).

## 1. Préparation réseau et pare-feu (5 min)

Ports utilisés, vérifiés dans le code (`crates/protocol/src/lib.rs`) :

| Port | Protocole | Rôle |
|---|---|---|
| 47800 | UDP | Session QUIC (`DEFAULT_PORT`, modifiable dans les Paramètres) |
| 47801 | UDP | Découverte LAN par balises broadcast (`DISCOVERY_PORT`) |

Sur **chaque** PC, au premier lancement, Windows propose d'autoriser
`ruststream.exe` : cocher **Réseau privé** et autoriser. Si la demande a été
refusée ou n'apparaît pas : Paramètres Windows → Confidentialité et sécurité →
Pare-feu… ou « Autoriser une application via le Pare-feu Windows Defender » →
ajouter `ruststream.exe` **et** `ruststream-cli.exe`, profils Privé
uniquement. Ne pas ouvrir les ports en profil Public.

Vérifier que les deux PC sont bien en profil réseau **Privé** (un profil
Public bloque le broadcast de découverte et souvent le trafic entrant).

Relever l'adresse IP locale de l'hôte (`ipconfig`, carte active) et la noter
dans la grille : c'est le repli si la découverte échoue (§6).

## 2. Collecte (à lancer sur chaque PC, avant toute session)

```powershell
powershell -ExecutionPolicy Bypass -File .\collect-session.ps1
```

Le script crée un dossier `session-AAAA-MM-JJ-HHMM\` avec un `infos.txt`
(machine, GPU, Windows, IP) et affiche les commandes de lancement qui
redirigent les journaux vers `logs.txt` de ce dossier. Suivre ses
instructions : **tous les journaux `tracing` partent sur stderr**, c'est la
redirection `2>` qui les capture.

Niveau de journalisation : `RUST_LOG=info` par défaut (c'est aussi le défaut
du code si la variable est absente). Passer en `RUST_LOG=debug` uniquement
pour reproduire un problème précis : le volume explose et peut perturber les
mesures de performance. Pour les scénarios de performance de la grille,
rester en `info`.

## 3. Validation matérielle sur le PC NVIDIA (scénario dédié, 10 min)

À faire sur le PC équipé de la **RTX 3070**, avant ou après la session à deux
PC, dans le dossier de collecte :

```powershell
$env:RUST_LOG = "info"
.\ruststream-cli.exe bench-loopback --size 1920x1080 --fps 60 --seconds 10 --encoder hardware --decoder hardware 2> bench-nvidia.txt
.\ruststream-cli.exe bench-capture --seconds 5 2> capture-nvidia.txt
```

À vérifier, dans cet ordre :

1. `bench-loopback --encoder hardware` **ne doit pas échouer** : en
   préférence `hardware`, l'absence de MFT matériel est une erreur franche
   (`create_encoder`, `crates/codec/src/lib.rs`), pas un repli.
2. Le nom de l'encodeur affiché par le benchmark doit être le **MFT NVIDIA**
   (le nom réel du MFT énuméré par Media Foundation est affiché, comme
   « Intel® Quick Sync Video H.264 Encoder MFT » l'est sur la machine Intel).
   C'est ce nom, copié tel quel, qui prouve la sélection — pas le GPU détecté
   par Windows.
3. `bench-capture` affiche aussi le nom du backend choisi en Auto sur le
   contenu réel de l'écran.
4. Refaire un tour en `--encoder auto` : si les journaux contiennent la ligne
   exacte
   `hardware encoder unavailable; using OpenH264`
   (ou, côté décodage, `hardware decoder unavailable; using OpenH264`),
   alors le chemin matériel n'a **pas** été pris en Auto sur cette machine :
   copier la ligne complète du `warn` (elle contient la raison, `%error`)
   dans la grille, et conclure « MFT NVIDIA non sélectionné en Auto, repli
   OpenH264 journalisé » — ne pas conclure à un bug de l'encodeur NVIDIA tant
   que la raison du `warn` n'est pas lue.
5. Reporter dans la grille : nom exact du MFT, encodage p50/p95, i/s
   décodées. Ces chiffres sont des mesures **boucle locale sur le PC
   NVIDIA** : ils valident la sélection du MFT, pas la session à deux PC.

## 4. Appairage pas à pas (10 min)

1. **Hôte** : lancer `ruststream.exe`, activer **Partager cet ordinateur**.
   Rien n'écoute tant que le partage est désactivé (SECURITY.md) : vérifier
   que le partage est bien actif avant d'accuser le réseau.
2. **Client** : lancer `ruststream.exe`. L'hôte doit apparaître dans la liste
   des ordinateurs découverts (balises UDP, port 47801). S'il n'apparaît pas
   après ~10 s, passer au repli du §6 et le noter dans la grille.
3. **Se connecter**. Un code à 6 chiffres s'affiche **des deux côtés**.
   Vérifier à voix haute qu'ils sont identiques (c'est le contrôle
   anti-homme-du-milieu du modèle SAS, SECURITY.md).
4. Confirmer sur le client, puis **Autoriser** sur l'hôte. Aucune image ni
   aucune entrée ne circule avant les deux confirmations.
5. La session démarre : relever dans la grille le nom de l'encodeur annoncé
   côté hôte, la résolution, les fps/débit affichés, et le RTT.
6. Terminer proprement par **Terminer** côté hôte au moins une fois dans la
   session, et vérifier côté client que la fin est propre (pas de gel).
7. **Reconnexion** : se reconnecter depuis le même client. Cette fois,
   **aucun appairage ne doit être demandé** (appareil de confiance) et la
   session doit démarrer directement. C'est un critère de la grille.

## 5. Ordre des scénarios (25 min)

Exécuter les scénarios de [GRILLE-RESULTATS.md](GRILLE-RESULTATS.md) dans cet
ordre, en relevant les mesures au fur et à mesure :

1. LAN filaire : bureau statique → vidéo plein écran → jeu lent → jeu rapide.
2. Changement de résolution de l'hôte en pleine session (Paramètres
   d'affichage Windows) : la session doit suivre (`SessionChanged` + image
   clé), sans redémarrage.
3. Écran pivoté : passer l'écran de l'hôte en portrait (90° ou 270°) avant
   une nouvelle session ; vérifier image droite et correspondance souris aux
   quatre coins (la rotation est appliquée à la capture et testée
   unitairement, mais jamais sur un écran pivoté réel).
4. Verrouillage / UAC : verrouiller la session hôte (`Win+L`) puis la
   rouvrir ; déclencher une invite UAC côté hôte. Attendu : perte d'accès
   capture pendant le bureau sécurisé (limite volontaire de Windows, pas un
   bug), reprise automatique après retour — le noter tel quel.
5. Déconnexion brutale : fermer le client sans terminer la session, taper
   quelques touches avant de fermer ; côté hôte, **aucune touche ne doit
   rester bloquée** (l'injecteur relâche tout à la déconnexion, SECURITY.md).
   Vérifier en ouvrant un champ texte sur l'hôte.
6. Wi-Fi : débrancher le câble du client, refaire bureau + vidéo. Relever la
   dégradation éventuelle (fps, images abandonnées) sans changer les seuils
   en cours de route : les critères Wi-Fi de la grille sont distincts.
7. Session longue : laisser tourner 15 min en usage libre pour le scénario
   « session longue » (peut chevaucher les points 2 à 5 si le temps manque,
   le noter).

À chaque scénario : une capture des statistiques affichées (overlay client)
ou une copie des lignes de `logs.txt` suffit, plus les trois nombres de la
grille relevés à la main. Ne pas relancer un scénario « pour avoir un
meilleur chiffre » sans le noter : la première mesure est le résultat.

## 6. Replis en cas de blocage

| Symptôme | Repli |
|---|---|
| L'hôte n'apparaît pas dans la liste | **Ajouter un ordinateur** avec l'IP relevée au §1 (découverte = simple indice, l'appairage reste obligatoire et authentifie l'hôte, SECURITY.md) |
| Connexion refusée / délai dépassé | Vérifier profil réseau Privé et autorisation pare-feu sur les **deux** PC, puis que « Partager » est actif côté hôte |
| Code d'appairage différent des deux côtés | **Stopper** : c'est exactement le cas que le SAS doit détecter. Ne pas forcer ; noter les deux codes et les empreintes courtes des journaux |
| Repli OpenH264 signalé (`warn` du §3) | Continuer la session (elle fonctionne en logiciel, plus lente) et le noter ; ne pas mélanger ses chiffres avec les scénarios matériel dans la grille |
| Image figée après changement de résolution | Attendre 5 s (demande d'image clé limitée à 1/250 ms côté client), puis terminer et relancer la session ; conserver `logs.txt` |

## 7. Clôture

- Remplir la grille entièrement, y compris les verdicts négatifs.
- Conserver les deux dossiers `session-*` (hôte et client) avec `infos.txt`,
  `logs.txt` et les sorties de benchmarks : ce sont les preuves de la
  session.
- Reporter dans PROGRESS.md (travail séparé, hors de ce kit) uniquement ce
  qui est effectivement observé, en distinguant filaire / Wi-Fi et matériel /
  logiciel.
