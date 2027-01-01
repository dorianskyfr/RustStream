# Avancement de RustStream

Dernière mise à jour : 2027-01-01. Ce fichier permet de reprendre le développement sans perdre les décisions.

## État actuel

Phases 0 et 1 terminées ; phase 2 fonctionnelle de bout en bout **en boucle locale**. Encodeur et décodeur H.264 matériels Media Foundation validés sur Intel Iris Xe ; repli OpenH264 disponible pour les deux. Mise à l'échelle de la résolution côté hôte ajoutée (tests unitaires verts ; test d'intégration en boucle locale écrit mais non exécuté dans la VM du 2027-01-01, UDP bloqué — voir les résultats ci-dessous). Incrustation du curseur distant implémentée de bout en bout (branche `feat/remote-cursor`) : parties portables testées unitairement, parties Windows (capture DXGI du pointeur, overlay Slint) **écrites mais ni compilées ni testées** — voir le détail ci-dessous. Débit adaptatif implémenté (politique testée unitairement, application OpenH264 testée, application Media Foundation écrite mais non compilée sous Windows) — voir le détail ci-dessous. Audio de bout en bout implémenté (capture WASAPI loopback → Opus → datagrammes QUIC → jitter → lecture WASAPI) : couche portable testée unitairement (dont un vrai aller-retour Opus), modules WASAPI **vérifiés en compilation pour la cible Windows mais jamais exécutés** — voir le détail ci-dessous. Pas encore testé entre deux PC physiques.

## Décisions structurantes

| Sujet | Décision | Référence |
|---|---|---|
| Interface | Slint 1.19 (licence Royalty-free, attribution dans À propos) | docs/adr/0001-ui-framework.md |
| Transport | QUIC (Quinn 0.11), TLS 1.3 ; contrôle et entrées en flux fiables, vidéo en datagrammes | ARCHITECTURE.md |
| Identité | Certificat ECDSA P-256 auto-signé par appareil, empreinte SHA-256, clé chiffrée DPAPI | SECURITY.md |
| Appairage | Code SAS à 6 chiffres issu d'un échange engagement/révélation, confirmé sur les deux appareils ; un client qui ne connaît pas l'hôte impose toujours l'appairage | SECURITY.md |
| Protocole | Version 2 (ALPN `ruststream/2`) : incompatible avec la v1 depuis l'appairage par engagement | crates/protocol |
| Capture | DXGI Desktop Duplication (copie GPU→CPU ; entrée CPU BGRA pour les deux encodeurs) | ARCHITECTURE.md |
| Codec | Encodage H.264 Constrained Baseline et décodage D3D11/DXVA via Media Foundation ; OpenH264 en repli journalisé ; choix Auto/Hardware/Software indépendants | crates/codec, docs/LICENSES.md (brevets) |
| Licence | MIT OR Apache-2.0 | LICENSE-* |

## Terminé et testé

- Workspace Cargo (12 crates), CI GitHub Actions (fmt, clippy, tests, build release, benchmark de fumée, cargo-deny).
- Protocole v1 : messages validés, encadrement borné, fragmentation/réassemblage vidéo (tests de perte, désordre, doublons, éviction, entrées malformées).
- Sécurité : identité persistante chiffrée DPAPI, vérificateurs TLS par empreinte, SAS, liste de confiance, révocation, limitation des tentatives.
- Réseau : endpoints QUIC, découverte LAN par balises UDP.
- Capture DXGI réelle (vérifiée sur Intel Iris Xe, 1920×1080 à 60 Hz, conscience DPI par écran).
- Encodage/décodage H.264 OpenH264 (aller-retour testé : erreur moyenne bornée, image clé forcée, changement de taille).
- Encodeur matériel asynchrone Media Foundation : MTA privé, BGRA→NV12 CPU avec tampon réutilisé, CBR, basse latence, sortie Annex-B avec SPS/PPS. Test réellement exécuté sur « Intel® Quick Sync Video H.264 Encoder MFT » : 16 images décodées par OpenH264, erreur moyenne rouge < 12, IDR forcées décodables isolément et passage 320×180→640×360. NVIDIA/AMD non testés.
- Décodeur « Microsoft H264 Video Decoder MFT (D3D11/DXVA; Intel(R) Iris(R) Xe Graphics) » : device matériel et textures NV12 liées au décodeur vérifiés, MTA privé, copie GPU→CPU et conversion BT.601 limitée vers RGBA avec tampons réutilisés (SSE2 exact sur x64, chemin scalaire pour les fins de ligne/autres architectures). Test matériel réellement exécuté : sortie dans le même appel pour chaque AU valide, erreur moyenne < 12 sur chaque canal RGB, 320×180→640×360, reprise sur IDR après P perdue ou corrompue. Le client affiche le nom réel et `bench-loopback` accepte `--decoder auto|hardware|software`.
- Entrées : injection `SendInput` avec relâchement garanti, hook clavier client, projection multi-écrans (tests unitaires).
- Moteur de session : tests d'intégration en boucle locale avec QUIC/TLS/H.264 réels : appairage, reconnexion épinglée, révocation, refus, imposteur, appairage désactivé, une seule session à la fois, confirmation locale obligatoire du code.
- Mise à l'échelle de la résolution côté hôte (`crates/capture/src/scale.rs`) : l'hôte applique la borne `max_width`/`max_height` de la demande du client (0 = natif, jamais d'agrandissement, ratio conservé, dimensions paires) en réduisant l'image BGRA par interpolation bilinéaire avant encodage ; la taille réduite est celle annoncée dans `Welcome`/`SessionChanged` et donnée à l'encodeur, y compris après un changement de taille de la source en cours de session. 10 tests unitaires (bornes, ratio, pixels exacts d'un redimensionnement 2×) et un test d'intégration en boucle locale (mire 1280×720 plafonnée à 640×360 : paramètres annoncés et images décodées vérifiés à 640×360). **Validation partielle : tests unitaires exécutés et verts ; pas encore validée en boucle locale complète ni entre deux PC physiques** — le test d'intégration n'a pas pu s'exécuter dans la VM Linux du 2027-01-01 (UDP bloqué, voir les résultats ci-dessous) et reste à faire passer sur une machine ordinaire.
- Incrustation du curseur distant (branche `feat/remote-cursor`, empilée sur la mise à l'échelle, non fusionnée) : position du pointeur hôte en datagrammes QUIC dédiés (`KIND_CURSOR = 0x02`, format fixe de 10 octets, le plus récent gagne, coordonnées normalisées `ABS_MAX` comme les entrées absolues) ; forme du curseur en message de contrôle fiable (`ControlMessage::CursorShape`, variante ajoutée en fin d'énumération sans changer `PROTOCOL_VERSION` — voir le commentaire dans `crates/protocol/src/control.rs`) ; conversions DXGI→RGBA portables (`crates/capture/src/cursor.rs` : couleur BGRA→RGBA avec alpha prémultiplié conservé, monochrome AND/XOR avec inversion approchée en noir semi-transparent, documentée) ; l'hôte interroge `FrameSource::cursor_state()` à chaque passage de capture et n'envoie que sur changement ; le client dispatche les datagrammes sur l'octet de type avant le réassembleur vidéo et expose `ClientEvent::CursorMoved`/`CursorShape` ; le bureau dessine la forme en overlay à la position normalisée (hotspot et facteur d'échelle de l'image appliqués) et masque le curseur local sur la zone de flux quand le curseur distant est visible. **Preuve : parties portables testées unitairement (9 tests ajoutés, voir les résultats du 2027-01-01) et moteur de session compilé (`cargo test -p ruststream-core --no-run`) ; la capture du pointeur dans `dxgi.rs` (position lue à chaque `AcquireNextFrame`, y compris les mises à jour pointeur seul, forme via `GetFramePointerShape`) et l'overlay Slint sont écrits mais NON compilés ni testés (le workspace complet ne se construit pas sous Linux) — validation renvoyée à la CI Windows et au PC de Dorian, comme l'essai deux PC. L'interaction entre position du pointeur et écrans pivotés fait partie de cette validation en attente.**
- Débit adaptatif (phase 3, partiel) : le débit négocié devient un plafond. Un contrôleur pur (`crates/core/src/adapt.rs`) consomme les rapports que le client envoyait déjà chaque seconde (`ClientReport` : images décodées/abandonnées cumulées, temps de décodage médian) plus l'aller-retour QUIC mesuré par l'hôte : baisse de ×0,7 si abandons > 5 % sur l'intervalle, RTT > 150 ms ou décodage plus lent que l'intervalle d'image ; remontée de ×1,15 après 5 intervalles sains consécutifs, jamais au-dessus du plafond ; plancher = max(500 kbit/s, 15 % du plafond) ; au plus un changement toutes les 2 s. Deltas de compteurs en arithmétique bouclée (le wrap est un delta normal), réinitialisation des compteurs détectée et re-baselinée, intervalles sans image neutres. Application : `VideoEncoder::set_bitrate`, « non supporté » par défaut (l'hôte le journalise et reste au débit fixe, jamais d'échec de session) ; OpenH264 recrée son encodeur en interne (le crate n'expose aucun réglage à chaud) et force une image clé à l'image suivante ; Media Foundation règle le MFT en marche via `CODECAPI_AVEncCommonMeanBitRate` sur son worker MTA, avec verdict renvoyé à l'appelant. Chaque changement de cible et chaque application sont journalisés avec leur raison ; `HostStats` expose le débit réellement appliqué. **Preuve : politique couverte par 13 tests unitaires exécutés et verts ; application OpenH264 couverte par un test d'aller-retour (recréation en cours de flux, image clé forcée, flux toujours décodable) ; application Media Foundation écrite mais NON compilée ni testée (code `cfg(windows)`, workspace non constructible sous Linux) ; aucune validation en session réelle — ni boucle locale complète (UDP bloqué dans la VM du 2027-01-01) ni deux PC.**
- Audio de bout en bout (phase 3, nouvelle crate `ruststream-audio`) : format négocié fixe 48 kHz stéréo, trames de 20 ms ; capture du son système de l'hôte en WASAPI loopback (périphérique de rendu par défaut, format mixte du périphérique converti : canaux, f32/i16, rééchantillonnage linéaire), encodage Opus 128 kbit/s (`Application::Audio` — contenu musical/système, pas seulement de la voix), transport en datagrammes QUIC dans la connexion authentifiée existante (type `0x03`, en-tête fixe séquence + horodatage, charge bornée à 4 000 octets, `crates/protocol/src/audio.rs`), tampon de jitter borné côté client (10 trames = 200 ms, insertion désordonnée, abandon des trames en retard, statistiques reçues/jouées/perdues/en retard/doublons), décodage Opus avec dissimulation de perte (PLC libopus) et lecture WASAPI sur le périphérique par défaut. Négociation : `audio: bool` ajouté en fin de `StreamRequest`/`SessionParams` (`PROTOCOL_VERSION` inchangé, même raisonnement que `CursorShape`) ; réglage `Settings::audio_enabled` (défaut oui), exposé dans les Paramètres du bureau (« Son de l'ordinateur distant ») ; les sources synthétiques (mire) et `bench-loopback` restent sans audio. Un échec audio (capture, codec, lecture) journalise un avertissement et la session vidéo continue. **Preuve : couche portable testée unitairement — 20 tests `ruststream-audio` exécutés et verts, dont un vrai aller-retour encode/décode Opus (libopus C compilé par `audiopus_sys` dans la VM Linux) et la PLC ; format de datagramme testé dans `ruststream-protocol` (19 tests verts) ; moteur de session et CLI compilés sous Linux (`ruststream-core` 17 tests verts, intégration `--no-run`, CLI `--all-targets`) ; application de bureau compilée sous Linux (`cargo check -p ruststream-desktop --all-targets`, UI Slint comprise). Les modules WASAPI (`wasapi.rs`, `wasapi_capture.rs`, `wasapi_play.rs`, `cfg(windows)`) ont été vérifiés par `cargo check --target x86_64-pc-windows-msvc` (compilation des types contre le crate `windows` 0.62.2, via une copie de la crate dont seul le module codec — déjà testé sous Linux — était remplacé par un stub, `audiopus_sys` ne sachant pas compiler en croisé pour MSVC depuis Linux) : ils compilent, mais n'ont jamais été exécutés, liés dans le binaire final ni entendus. Aucune validation en session réelle — ni boucle locale (UDP bloqué dans la VM du 2027-01-01) ni deux PC. Limites assumées : rééchantillonnage linéaire (qualité suffisante pour ce chantier, pas de filtre polyphase), ancrage de séquence du jitter sur le premier paquet reçu (une dérive de session ultérieure compte comme perte), volume non géré (plein).**
- CLI : `info`, `host`, `connect`, `trusted`, `bench-loopback`, `bench-capture`.
- Application de bureau : nouvelle interface (fond marine, cartes en verre, barre latérale à icônes, carte principale avec sélecteur d'ordinateur, débit et latence en direct avec courbes, vignettes d'ordinateurs, barre de titre sombre). Session réelle lancée **depuis l'interface** entre deux instances sur le même PC (`RUSTSTREAM_CONFIG_DIR`) : même code affiché des deux côtés, appairage, flux reçu (≈ 2,5 Mbit/s, aller-retour 0,4 ms en boucle locale), fin de session par « Terminer ».

## En cours

- Essai entre deux PC physiques.

## Restant (par phase)

- **Phase 2** : essai réel entre deux PC Windows ; incrustation du curseur distant **implémentée mais à valider sous Windows** (compilation CI + session réelle : formes couleur et monochrome, hotspot, masquage du curseur local — voir « Terminé et testé ») ; **écrans pivotés (portrait)** : la rotation DXGI est désormais appliquée à la copie (`crates/capture/src/rotate.rs`, tests unitaires des 4 orientations), mais **pas encore validée sur un vrai écran pivoté** (y compris la position du pointeur sur ces écrans).
- **Phase 3** : validation des MFT NVIDIA/AMD, entrée et rendu GPU sans copie CPU, manettes, souris relative et verrouillage du curseur, mesure du temps d'affichage. (Le débit adaptatif et l'audio WASAPI + Opus sont implémentés — voir « Terminé et testé » — mais restent à valider en session réelle ; l'audio n'a jamais été exécuté sous Windows.)
- **Phase 4** : audit des pilotes USB (usbipd-win, usbip-win2), redirection USB encapsulée dans QUIC.
- **Phase 5** : traversée NAT, relais auto-hébergeable, reconnexion automatique.
- **Phases 6-7** : profilage, rendu par texture GPU partagée, installateur, mises à jour, audit de sécurité.

## Blocages

- **NASM absent** sur la machine de développement : OpenH264 est compilé sans SIMD (encodage 1080p ≈ 51 ms p50 sur le bureau réel). L'installer demande des droits administrateur (en attente d'accord).
- Un seul PC disponible : les essais entre deux machines restent à faire.

## Prochaine tâche prioritaire

1. Essai entre deux PC physiques (vidéo, entrées, reconnexion).
2. Réduire les copies GPU/CPU et valider Media Foundation sur d'autres GPU.

## Commandes de reproduction

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets
cargo test --workspace
cargo build --release
target/release/ruststream-cli.exe bench-loopback --size 1920x1080 --fps 60 --seconds 10
target/release/ruststream-cli.exe bench-capture --seconds 5
```

## Derniers résultats de tests

2027-01-01 — audio de bout en bout (branche `main` locale), VM Linux x64, Rust 1.101.0 :
- **Prérequis vérifié avant tout le chantier** : le crate `opus` 0.3.1 (`audiopus_sys` compile le libopus C embarqué avec `cc`, aucun libopus système présent) se compile dans cette VM et un aller-retour encode/décode réel passe (test `codec::tests::round_trip_tone_is_recognisable` : erreur absolue moyenne alignée < 0,05 sur un sinus 440 Hz à deux gains, voir ci-dessous).
- `cargo fmt --all -- --check` : OK ; `cargo clippy -p ruststream-audio -p ruststream-protocol -p ruststream-core -p ruststream-network --all-targets` : **0 avertissement**.
- `cargo test -p ruststream-audio` : **20 tests, 20 réussis** (codec Opus : aller-retour réel, PLC après perte, paquets invalides rejetés ; jitter : ordre, désordre, retard, doublons, wrap de séquence, débordement, PLC sur trou ; conversions f32/i16, canaux, rééchantillonnage linéaire et convertisseurs capture/lecture).
- `cargo test -p ruststream-protocol` : **19 tests, 19 réussis** (17 + 2 datagrammes audio : aller-retour, en-têtes et charges rejetés).
- `cargo test -p ruststream-core --lib` : **17 tests, 17 réussis** (dont le défaut `audio_enabled` et la demande de flux) ; `--tests --no-run` : les tests d'intégration **compilent** (non exécutés, UDP bloqué, baseline connue) ; `cargo check -p ruststream-cli --all-targets` : OK ; `cargo check -p ruststream-desktop --all-targets` : **OK** (le bureau, UI Slint comprise, compile sous Linux avec le nouveau réglage).
- **Vérifié en compilation seulement** : les modules WASAPI compilent pour `x86_64-pc-windows-msvc` (`cargo check` sur une copie de la crate à codec stubé, voir « Terminé et testé ») et passent Clippy pour cette cible. **Jamais exécutés** : aucune capture, aucun son, aucune session audio réelle — validation renvoyée à la CI Windows (liaison complète) et au PC de Dorian (écoute réelle, boucle locale et deux PC).

2027-01-01 — débit adaptatif (branche `main` locale), VM Linux x64, Rust 1.101.0 :
- `cargo fmt --all -- --check` : OK ; `cargo clippy -p ruststream-core -p ruststream-codec -p ruststream-protocol --all-targets` : 0 avertissement.
- `cargo test -p ruststream-core --lib` : **17 tests, 17 réussis**, dont les **13 nouveaux tests de `adapt`** (baisse sur pertes/RTT/décodage lent, refroidissement de 2 s, remontée après 5 intervalles sains plafonnée au plafond négocié, plancher jamais franchi, absence d'oscillation en alternance sain/mauvais, wrap des compteurs, réinitialisation des compteurs, intervalle vide neutre, premier rapport sans historique).
- `cargo test -p ruststream-codec` : **4 tests, 4 réussis**, dont le nouveau `set_bitrate_recreates_and_forces_keyframe` (OpenH264 : no-op à débit égal, recréation à débit différent, image clé forcée, flux décodable après recréation, débit 0 rejeté). Les tests matériels Media Foundation sont `cfg(windows)` : absents de cette exécution.
- `cargo test -p ruststream-protocol` : **17 tests, 17 réussis** (protocole non modifié, non-régression).
- `cargo test -p ruststream-core --tests --no-run` : les tests d'intégration en boucle locale **compilent** mais n'ont pas été exécutés (UDP bloqué dans cette VM, baseline connue) ; `cargo check -p ruststream-cli --all-targets` : OK (`HostStats` enrichi du débit appliqué).
- **Non compilé, non testé** : l'application Media Foundation de `set_bitrate` (`crates/codec/src/mf_backend.rs`, `cfg(windows)`) — relue contre les patterns du fichier (même helper `set()` et même propriété qu'à l'initialisation), validation renvoyée à la CI Windows et au PC de Dorian. Aucune session réelle (boucle locale ou deux PC) n'a exercé l'adaptation de bout en bout.

2027-01-01 — incrustation du curseur distant (branche `feat/remote-cursor`), VM Linux x64, Rust 1.101.0 :
- `cargo fmt --all -- --check` : OK.
- `cargo clippy -p ruststream-protocol -p ruststream-capture -p ruststream-network -p ruststream-core --all-targets` : 0 avertissement Clippy sur le code (reste l'avertissement de manifeste préexistant « dépendance `tracing` inutilisée » dans `ruststream-capture` sous Linux, le code concerné étant le module Windows).
- `cargo test -p ruststream-protocol` : **17 tests, 17 réussis** (13 + 3 datagrammes curseur + 1 forme en contrôle : aller-retour, longueurs et valeurs rejetées, bornes de validation).
- `cargo test -p ruststream-capture` : **23 tests, 23 réussis** (18 + 5 conversions de formes : canaux couleur, pitch, les 4 combinaisons AND/XOR monochromes, padding et bits de queue).
- `cargo test -p ruststream-network` : 1 réussi, **1 échoué pour la raison d'environnement déjà documentée** (`listener_receives_unicast_beacon` : `sendto` UDP → `EPERM` dans cette VM ; le test et le module découverte ne sont pas touchés par ce changement).
- `cargo test -p ruststream-core --lib` : **4 tests, 4 réussis** ; `--no-run` : les tests d'intégration en boucle locale **compilent** mais n'ont pas été exécutés (UDP bloqué dans cette VM, baseline connue : ils échouent à l'identique sur le code non modifié). Aucun test d'intégration curseur ajouté : la source de test (`TestPattern`) ne rapporte pas de pointeur et il n'existe pas de point d'injection de source personnalisée dans `SourceKind`.
- **Non compilé, non testé** : `crates/capture/src/dxgi.rs` (parties pointeur) et `apps/desktop` (branchement des événements + overlay Slint) — le workspace complet ne se construit pas sous Linux. Les signatures `GetFramePointerShape` / `DXGI_OUTDUPL_POINTER_SHAPE_INFO` ont été vérifiées contre la documentation du crate `windows` 0.62, et `rustfmt` parse les fichiers, mais cela ne vaut ni compilation ni essai réel.

2027-01-01 — mise à l'échelle de la résolution côté hôte, VM Linux x64, Rust 1.101.0 :
- `cargo fmt --all -- --check` : OK.
- `cargo clippy -p ruststream-capture -p ruststream-protocol --all-targets` et `-p ruststream-core` : 0 avertissement Clippy (reste un avertissement de manifeste préexistant, « dépendance `tracing` inutilisée » dans `ruststream-capture`, présent à l'identique sur le code non modifié).
- `cargo test -p ruststream-capture -p ruststream-protocol` : **31 tests, 31 réussis** (capture 18, dont les 10 nouveaux tests de `scale` ; protocol 13).
- `cargo test -p ruststream-core` : unitaires **4 réussis** ; intégration en boucle locale **2 réussis, 4 échoués pour une raison d'environnement, pas de code** : cette VM bloque l'UDP (`sendto` sur 127.0.0.1 → `EPERM`, vérifié hors Rust avec Python ; le TCP loopback passe), donc la connexion QUIC expire après 10 s avant tout établissement de session. Échec identique sur le code non modifié (`git stash`) : 2 réussis / 3 échoués avant le changement, 2 réussis / 4 échoués après — l'échec supplémentaire est le nouveau test de plafonnement, qui échoue au même endroit (connexion) et reste donc **à valider sur une machine où l'UDP loopback est permis**. Les deux tests qui réussissent sont ceux qui n'établissent pas de session.

2026-11-20 — ajout du décodeur MF, Windows x64, Rust 1.100.0, bac à sable Codex :
- `cargo fmt --all -- --check` : OK ; `cargo clippy --workspace --all-targets` : 0 avertissement Clippy.
- Codec : **8 tests réussis**, dont le véritable décodeur D3D11/DXVA Intel (non sauté), les changements de taille, la reprise après perte/corruption et la comparaison SSE2/scalaire octet par octet avec padding/crop/fins de ligne.
- `cargo test --workspace` (session utilisateur normale) : **67 tests, 67 réussis** après fusion avec la correction de rotation (61 sur la branche du décodeur), dont `dpapi_roundtrip` (il n'échoue que dans le bac à sable de Codex).
- Décodage 1080p, deux tours indépendants : DXVA 7,4-7,6 ms p50 contre 10,0-10,1 ms pour OpenH264, et environ 18 % de temps processeur en moins (voir BENCHMARKS.md).
- Deux paires de mesures release 1080p, 60 i/s demandées, 10 s, encodeur matériel fixe : décodage matériel p50/p95 **7,00 / 7,61 ms** puis **6,68 / 8,04 ms** ; OpenH264 **6,12 / 7,45 ms** puis **9,84 / 13,11 ms**. Deuxième paire : capture→décodé **20,76 / 23,16 ms** et **59,8 i/s** en matériel, **23,90 / 29,33 ms** et **56,2 i/s** en logiciel. Les cadences et images abandonnées varient entre paires ; pas de gain systématique ni de 60 i/s garanties. Les quatre sorties sont conservées dans [BENCHMARKS.md](BENCHMARKS.md).

2026-11-20 — état avant l'ajout du décodeur MF (session utilisateur normale) :
- `cargo fmt --all -- --check` : OK.
- `cargo clippy --workspace --all-targets` : 0 avertissement Clippy.
- Codec : **6 tests réussis**, dont le véritable aller-retour matériel Intel (non sauté), IDR forcées et redimensionnement.
- `cargo test --workspace` (session utilisateur normale) : **59 tests, 59 réussis**, dont `dpapi_roundtrip`. Ce test échoue seulement dans le bac à sable de Codex (`CryptProtectData` : « fichier introuvable »), pas sur la machine.
- Boucle 1080p, 60 i/s demandées, 10 s, release, deux séries indépendantes : encodage matériel p50 **15,7 à 22,7 ms** contre **112 à 210 ms** en logiciel ; i/s décodées **32 à 36** contre **4 à 9**. Le décodage OpenH264 (≈ 23 ms) devient le goulot ; pas de 60 i/s soutenues. Voir [BENCHMARKS.md](BENCHMARKS.md).

Historique — 2026-11-17, Windows 11, Rust 1.100.0 :
- `cargo fmt --all -- --check` : OK.
- `cargo clippy --workspace --all-targets` : 0 avertissement.
- `cargo test --workspace` : **56 tests, 56 réussis** (protocol 13, security 13, input 5, intégration en boucle locale 5, core 4, codec 3, telemetry 3, platform-windows 3, desktop 3, capture 2, network 2).
- Revues Codex : 1re revue (SAS forçable hors ligne, image clé, zone d'écran, barre d'outils, tâches de session, saisie CLI) corrigée ; 2e revue (version du protocole, annulation d'appairage par identifiant, réponses anticipées en CLI) corrigée. Limite de 2 passes atteinte sur ce sujet.
- Application de bureau : Accueil, Performances et Paramètres vérifiés par capture de la fenêtre ; session réelle entre deux instances locales réussie depuis l'interface.
