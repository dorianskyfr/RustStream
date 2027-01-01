# Audit d'état — RustStream (Étape 0)

Établi le 2027-01-01 par lecture du code et des documents du dépôt, au commit
`3a27e04` (« Update test count after merging rotation and decoder », branche
`main`). Aucune ligne de ce tableau n'affirme un essai entre deux PC physiques :
**il n'en a jamais eu** (PROGRESS.md, « Pas encore testé entre deux PC
physiques »).

Échelle des états, du plus faible au plus fort : **implémenté** (le code
existe) → **compilé CI** (le job Windows de `.github/workflows/ci.yml` fait
fmt, clippy, `cargo test --workspace`, build release et un benchmark de fumée)
→ **testé unitairement** → **testé boucle locale** (deux instances ou
hôte+client dans un processus, même machine, QUIC/TLS réels) → **testé 2 PC**
(jamais atteint à ce jour).

## Tableau d'état

| Fonctionnalité | État réel | Preuve |
|---|---|---|
| Capture DXGI Desktop Duplication | Testé boucle locale (machine de développement) | `crates/capture/src/dxgi.rs` ; capture réelle vérifiée sur Intel Iris Xe 1920×1080 à 60 Hz (PROGRESS.md, « Terminé et testé ») ; `bench-capture` du 2026-11-16 dans BENCHMARKS.md (acquisition + copie p50 4,66 ms, n=79) |
| Rotation DXGI (écrans pivotés) | Testé unitairement, **non validé sur écran pivoté réel** | `crates/capture/src/rotate.rs`, tests `identity_drops_padding`, `rotate_180`, `rotate_90`, `rotate_270`, `rotations_compose`, `odd_sizes_are_cropped_to_even` ; PROGRESS.md : « pas encore validée sur un vrai écran pivoté » |
| Mise à l'échelle de la résolution | **Non intégré à `main`** — en cours d'implémentation sur une autre branche | Le protocole prévoit la demande (`StreamRequest.max_width/max_height`, `crates/protocol/src/control.rs`) et `Settings::stream_request` les met à 0 = natif (`crates/core/src/settings.rs`) ; l'hôte diffuse la résolution native (README.md, « Limites connues » ; ARCHITECTURE.md, « pas de mise à l'échelle ») |
| Encodeur matériel Media Foundation | Testé unitairement sur matériel réel (Intel) + boucle locale | `crates/codec/src/mf_backend.rs` énumère les MFT via `MFTEnumEx` avec `MFT_ENUM_FLAG_HARDWARE \| MFT_ENUM_FLAG_SORTANDFILTER` (générique vendeur, aucun SDK NVENC natif) ; test réel `hardware_roundtrip_keyframe_and_resize` exécuté sur « Intel® Quick Sync Video H.264 Encoder MFT » (PROGRESS.md) ; benchmarks du 2026-11-20 dans BENCHMARKS.md et `docs/benchmarks/2026-11-20-hardware.txt` |
| Sélection d'encodeur dans le chemin par défaut | Implémenté, testé boucle locale | `create_encoder` (`crates/codec/src/lib.rs`) : en préférence `Auto` (défaut du desktop, `apps/desktop/src/main.rs`, et du CLI, `apps/cli/src/main.rs`), Media Foundation d'abord sous Windows ; en `Hardware`, l'échec est une erreur ; en `Software`, OpenH264 direct |
| Décodeur matériel Media Foundation (D3D11/DXVA) | Testé unitairement sur matériel réel (Intel) + boucle locale | `crates/codec/src/mf_decoder.rs` (`MfDecoder`) ; test réel `hardware_decoder_roundtrip_resize_and_loss_recovery` ; `create_decoder` suit la même logique Auto/Hardware/Software ; benchmarks du 2026-11-20 et sorties `docs/benchmarks/2026-11-20-decoder-*.txt` |
| Repli OpenH264 (encodage et décodage) | Testé unitairement + boucle locale, **jamais silencieux** | `crates/codec/src/openh264_backend.rs` ; le repli Auto journalise en `warn` : `hardware encoder unavailable; using OpenH264` et `hardware decoder unavailable; using OpenH264` (`crates/codec/src/lib.rs`) ; aller-retour logiciel testé (PROGRESS.md) |
| MFT NVIDIA / AMD | Implémenté (via Media Foundation), **non validé** | Même énumération générique que Quick Sync ; PROGRESS.md : « NVIDIA/AMD non testés », « validation des MFT NVIDIA/AMD » en phase 3 ; BENCHMARKS.md : « NVIDIA/AMD […] n'ont pas été exécutés sur cette machine » |
| Transport QUIC + TLS 1.3 | Testé boucle locale | Quinn 0.11, ALPN `ruststream/2` (`crates/network`, `crates/protocol`) ; tests d'intégration `crates/core/tests/loopback.rs` avec QUIC/TLS/H.264 réels |
| Appairage SAS (commit-reveal) | Testé unitairement + boucle locale | `crates/security/src/pairing.rs`, modèle dans SECURITY.md ; tests loopback `pairing_streaming_reconnect_and_revocation`, refus, imposteur, appairage désactivé, confirmation locale obligatoire (PROGRESS.md) |
| Confiance / révocation / limite d'essais | Testé boucle locale | `crates/security/src/trust.rs`, `limiter.rs` (5 échecs/IP/minute, SECURITY.md) ; révocation exercée dans `pairing_streaming_reconnect_and_revocation` ; `ruststream-cli trusted --revoke` |
| Découverte LAN | Testé unitairement, non éprouvé sur un vrai LAN à 2 machines | Balises UDP broadcast sur `DISCOVERY_PORT` = 47801 (`crates/protocol/src/lib.rs`, `crates/network/src/discovery.rs`), test `beacon_roundtrip_and_validation` ; balises non authentifiées par conception, simples indices (SECURITY.md) |
| Entrées clavier/souris (absolues) | Testé unitairement + boucle locale (même PC, 2 instances) | `crates/input` (injection `SendInput`, relâchement garanti à la déconnexion), hook clavier client, projection multi-écrans ; session réelle depuis l'interface entre deux instances sur le même PC (PROGRESS.md) |
| Souris relative / verrouillage du curseur | Partiel : défini au protocole, appliqué côté hôte, **jamais émis par le client** | `InputEvent::MouseMoveRel` (`crates/protocol/src/input.rs`) est traduit en `SendInput` relatif dans `crates/input/src/windows.rs`, mais aucun code client ne l'envoie ; PROGRESS.md range « souris relative et verrouillage du curseur » en phase 3 |
| Incrustation du curseur distant | **Non implémenté** | Dans `crates/capture/src/dxgi.rs`, quand seul le pointeur bouge (`LastPresentTime == 0` ou `AccumulatedFrames == 0`), `next_frame` retourne `Ok(false)` donc `None` : ni position ni forme du pointeur ne sont lues ; README.md : « curseur distant non dessiné (le curseur local reste visible) » |
| Statistiques de session | Implémenté, boucle locale | Hôte : `HostStats` ~1/s (fps, débit, `encode_us`, RTT QUIC) dans `crates/core/src/host.rs` ; client : `SessionStats` (`crates/telemetry/src/lib.rs`) — fps, débit, RTT, `frames_dropped`, `decode_us`, `end_to_end_us` ; `ClientReport` périodique client→hôte (`crates/protocol/src/control.rs`, émis dans `crates/core/src/client.rs`) |
| Export structuré d'un journal par session | **Non implémenté** | Les journaux `tracing` partent sur stderr (`EnvFilter`/`RUST_LOG`) dans le CLI et le desktop ; aucun fichier de résumé de session n'est écrit. Voir le kit : `docs/validation/README.md` |
| Débit adaptatif | **Non implémenté** | `Profile::Auto` est une configuration fixe : « Dynamic adaptation is not implemented yet » (`crates/core/src/settings.rs`) ; profils Auto/Performance/Qualité = (60 i/s, 20 Mbit/s), (120 i/s, 15 Mbit/s), (60 i/s, 40 Mbit/s) |
| Audio (WASAPI + Opus) | **Non implémenté** | Phase 3 dans PROGRESS.md ; aucun code audio dans le dépôt |
| Manettes | **Non implémenté** | Phase 3 dans PROGRESS.md ; aucun code manette dans le dépôt |
| Redirection USB | **Non implémenté** | Phase 4 ; architecture seulement envisagée dans ARCHITECTURE.md, aucun pilote installé (SECURITY.md) |
| Traversée NAT / relais | **Non implémenté** | Phase 5 dans PROGRESS.md ; pas d'UPnP, aucune ouverture automatique de port (SECURITY.md) |
| Reconnexion automatique | **Non implémenté** | Phase 5 dans PROGRESS.md ; la reconnexion manuelle d'un appareil appairé est testée en boucle locale, sans ré-appairage |
| Installateur / mises à jour | **Non implémenté** | Phases 6-7 dans PROGRESS.md ; la CI publie un artefact de build de développement (`ruststream-dev-windows-x64`), pas un installateur |

## Faits transverses

- Suite de tests au dernier état documenté : **67 tests, 67 réussis**
  (`cargo test --workspace`, session Windows normale, 2026-11-20,
  PROGRESS.md), dont les tests matériels Intel réellement exécutés.
- Le nom réel du backend choisi remonte dans les événements de session
  (`HostEvent::SessionStarted.encoder`) et dans les benchmarks :
  `ruststream-cli bench-loopback --encoder auto|hardware|software
  --decoder auto|hardware|software`, `ruststream-cli bench-capture`.
- La mesure « capture → décodé » (`end_to_end_us`) utilise l'horloge murale de
  l'hôte : elle n'est valide qu'en boucle locale (même horloge). Entre deux
  PC, elle exige des horloges synchronisées (BENCHMARKS.md, méthodologie ;
  commentaire de `SessionStats` dans `crates/telemetry/src/lib.rs`).
- Le temps d'affichage (présentation Slint) n'est mesuré nulle part
  (BENCHMARKS.md).

## Écarts doc/code constatés

1. **README.md périmé sur le codec** (correction en cours sur une autre
   branche, hors de ce kit) : la page d'accueil affirme « l'encodage est
   **logiciel** et donc lent », « Vidéo H.264 (OpenH264, **logiciel**) »,
   range l'encodage/décodage matériel dans « Pas encore disponible » et liste
   « Encodage logiciel : 1080p loin de 60 i/s » en limite connue. Le code dit
   l'inverse pour l'encodage comme pour le décodage : chemin matériel Media
   Foundation par défaut en Auto, validé sur Intel Iris Xe (voir lignes
   ci-dessus). Ce qui reste vrai dans le README : le matériel n'est validé
   que sur Intel, et la résolution native sans mise à l'échelle (en cours de
   correction sur l'autre branche).
2. **ARCHITECTURE.md décrit le pipeline OpenH264 seul** : le tableau des
   crates donne pour `codec` « backend OpenH264 (logiciel) », le pipeline
   « état actuel » enchaîne « BGRA→I420 → OpenH264 (logiciel) » et les limites
   connues citent « encodage logiciel ». Les backends Media Foundation
   (encodeur MFT, décodeur D3D11/DXVA) n'y apparaissent que dans la « cible »
   phases 3/6, alors qu'ils sont implémentés et constituent le chemin par
   défaut sous Windows.
3. **ARCHITECTURE.md parle du « Protocole (v1) »** pour les messages de
   contrôle alors que PROGRESS.md et le code sont en version 2
   (ALPN `ruststream/2`, incompatible avec la v1 depuis l'appairage par
   engagement). Sans gravité fonctionnelle, à corriger avec le point 2.
4. BENCHMARKS.md et PROGRESS.md, eux, sont **cohérents avec le code** : ce
   sont eux qui documentent les mesures matérielles Intel, avec sorties brutes
   conservées dans `docs/benchmarks/`. Aucune affirmation de performance de ce
   kit ne vient d'ailleurs que de ces deux fichiers.
