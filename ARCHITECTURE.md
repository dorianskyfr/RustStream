# Architecture de RustStream

## Vue d'ensemble

```
apps/desktop  (Slint, hôte + client)      apps/cli (hôte sans interface, client, benchmarks)
        \                                   /
         └──────────── crates/core ────────┘   moteur de session (hôte, client, réglages)
             │        │        │       │       │
        network   capture   codec   input   telemetry
             │                                  
   protocol, security                platform-windows (DPAPI, GPU, DPI, timers)
```

Dépendances unidirectionnelles : `protocol`, `security` et `telemetry` sont portables et sans code Windows ; tout le code Windows est derrière `cfg(windows)` (`capture::dxgi`, `input::windows`, `platform-windows`).

| Crate | Rôle |
|---|---|
| `protocol` | Messages versionnés (postcard), encadrement des flux, fragmentation/réassemblage vidéo |
| `security` | Identité d'appareil, empreintes, code d'appairage (SAS), liste de confiance, configurations TLS, limitation des tentatives |
| `network` | Endpoints QUIC (Quinn), E/S de messages, envoi vidéo en datagrammes, découverte LAN |
| `capture` | Capture DXGI Desktop Duplication ; mire synthétique pour tests/benchmarks |
| `audio` | Capture WASAPI loopback et lecture WASAPI (Windows), codec Opus, tampon de jitter, conversions de format et rééchantillonnage |
| `codec` | Traits encodeur/décodeur ; Media Foundation matériel (encodeur MFT, décodeur D3D11/DXVA — validés sur Intel Iris Xe) et OpenH264 logiciel en repli |
| `input` | Injection `SendInput` avec suivi des touches enfoncées ; hook clavier côté client |
| `telemetry` | Percentiles exacts sur fenêtre glissante, débits ; 100 % local |
| `platform-windows` | DPAPI, énumération GPU, nom de machine, conscience DPI, timer 1 ms |
| `core` | Sessions hôte/client, appairage, réglages persistants |
| `relay` | Serveur de rendez-vous auto-hébergeable (`ruststream-relay`) : codes de session, introduction d'adresses, transfert opaque de datagrammes QUIC |

## Transport

Une connexion QUIC (TLS 1.3, ALPN `ruststream/2`, port UDP 47800 par défaut) porte quatre canaux séparés par exigence de livraison :

| Canal | Mécanisme QUIC | Contenu |
|---|---|---|
| Contrôle | flux bidirectionnel fiable | `Hello`, appairage, `Welcome`, demandes d'image clé, statistiques, `Goodbye` |
| Entrées | flux unidirectionnel fiable client→hôte | événements clavier/souris (un relâchement de touche ne doit jamais être perdu) |
| Vidéo | datagrammes non fiables | fragments d'images encodées |
| Audio | datagrammes non fiables | une trame Opus par datagramme (type `0x03`) : 48 kHz stéréo, trames de 20 ms, séquence et horodatage en en-tête fixe ; tampon de jitter borné et dissimulation de perte (PLC) côté client |

Les lecteurs de flux tournent dans des tâches dédiées qui alimentent des canaux : toutes les boucles `select!` sont annulables sans perte de données.

Paramètres de transport : keep-alive 2 s, timeout d'inactivité 10 s, tampons de datagrammes bornés (2 Mo en émission). En congestion, Quinn abandonne les datagrammes les plus anciens : une image périmée est sacrifiée plutôt que de retarder la plus récente.

### Protocole (v2)

Messages de contrôle encodés en postcard, préfixés par une longueur `u32` LE (max 64 Kio, vérifiée avant toute allocation). Chaque message décodé est validé sémantiquement (bornes de résolution, fps, débit, longueur des noms, caractères de contrôle).

Fragment vidéo (en-tête fixe de 18 octets, sans serde sur le chemin critique) :

| Octets | Champ |
|---|---|
| 0 | type (`0x01` = vidéo) |
| 1–4 | `frame_id` u32 |
| 5–6 | index du fragment u16 |
| 7–8 | nombre de fragments u16 (≤ 4096) |
| 9 | drapeaux (bit 0 = image clé) |
| 10–17 | horodatage de capture (µs Unix, horloge de l'hôte) |

Réassemblage : au plus 4 images en cours ; **l'image la plus récente gagne** — dès qu'une image est complète, toute image plus ancienne incomplète est abandonnée. Un trou (`lost_before > 0`) sur une image non clé fait passer le client en attente d'image clé (demande limitée à une toutes les 250 ms).

## Connexion par Internet : rendez-vous, perforation NAT, relais (phase 5)

Quand le client ne peut pas joindre l'hôte directement, les deux postes passent par un **relais** auto-hébergeable (`ruststream-relay`, UDP 47802 par défaut, aucune persistance). Le protocole de rendez-vous est défini dans `crates/protocol/src/rendezvous.rs` (postcard, un message par datagramme, analyse stricte) ; la logique du relais est une table pure testée unitairement (`crates/relay/src/table.rs`) ; l'orchestration côté pairs vit dans `crates/core/src/relay.rs`.

Chaque pair utilise **deux sockets** : un socket UDP éphémère de rendez-vous (messages du protocole) et le socket QUIC de son endpoint. L'adresse publique du socket QUIC — le mapping NAT que le relais doit connaître — ne peut pas être déclarée, seulement *observée* : chaque pair envoie donc au relais un datagramme `Bind` **depuis un clone du socket de son endpoint Quinn** (`transport::server_endpoint_shared` / `client_endpoint_dual`), ce qui prouve qu'il sort par le même socket local que le trafic QUIC.

Flux :

1. L'hôte envoie `Register{code, empreinte, candidats}` ; le relais répond `Registered{token}` ; l'hôte envoie `Bind{token, Host}` depuis son socket QUIC.
2. Le client envoie `Join{code, empreinte du client, candidats}` ; le relais répond `Joined{token}` + `Introduce{adresse QUIC observée de l'hôte, ses candidats}` et notifie l'hôte (`Introduce{candidats du client}`). Le client envoie `Bind{token, Client}` ; le relais retransmet à l'hôte l'adresse QUIC observée du client. L'empreinte du client ne sert qu'à la reprise d'emplacement après reconnexion (même appareil, nouvelle adresse de rendez-vous : emplacement repris, ancienne adresse QUIC oubliée ; tout autre appareil est refusé) — elle n'authentifie rien.
3. Le client ouvre sa connexion QUIC **vers l'adresse du relais** : le relais transfère les paquets entre les deux adresses QUIC liées (table par code, expiration 120 s renouvelée par le trafic, plafonds : 4 096 octets/paquet, 30 000 paquets/s et 25 Mo/s par session). L'hôte accepte la connexion comme une connexion ordinaire — son pair est l'adresse du relais — et la session (TLS, appairage, flux) est strictement identique au cas direct.
4. **Perforation NAT** (en parallèle, avant tout `Hello`) : le client tente une connexion QUIC directe vers l'adresse publique observée de l'hôte puis ses candidats déclarés (plan d'essais pur et testé : adresse observée d'abord, candidats du même LAN apparent ensuite ; fenêtre de 6 s, un essai toutes les 1,2 s). L'hôte, dès l'introduction, lance une connexion-sonde vers l'adresse observée du client pour ouvrir le mapping de son propre NAT (l'endpoint du client est dual : il peut recevoir cette sonde, qu'il refuse — seuls ses paquets comptent). Si une connexion directe **initiée par le client** aboutit dans la fenêtre, la connexion relayée est fermée et la session démarre sur la directe ; sinon elle reste relayée. Le choix du chemin a lieu entièrement avant la poignée de main de session : ni `host.rs` ni le reste de `client.rs` ne savent quel chemin a gagné.

Limites du mécanisme, assumées et documentées :

- Côté hôte, une session relayée apparaît venir de l'adresse du relais : la limitation des tentatives (par IP) est partagée entre tous les clients d'un même relais.
- Pas de migration en cours de session : le chemin est choisi à la connexion ; si le NAT réassigne un mapping en pleine session relayée, la connexion QUIC meurt (timeout d'inactivité) et il faut se reconnecter.
- Le client doit pouvoir joindre le relais en UDP sortant ; les NAT à mapping dépendant de la destination pour les deux postes à la fois (cas les plus durs) resteront sur le chemin relayé — c'est exactement son rôle.
- Le code de session (30 bits) est un identifiant de rendez-vous, pas un authentifiant : voir SECURITY.md.

**État de validation** : logique pure testée unitairement (codes, messages, table du relais, plan de perforation), binaires compilés, **aucun essai réseau réel** — ni en boucle locale (UDP bloqué dans la VM de développement du 2027-01-01) ni par Internet. Validation à faire : deux machines + un relais sur VPS (voir PROGRESS.md).

## Reconnexion automatique (phase 5, partie B)

Le client est supervisé (`client::supervise`) : il exécute des tentatives de session et classe la fin de chacune — déconnexion de l'utilisateur, fin décidée par l'hôte (`Goodbye`, fermeture propre), erreur fatale (refus, incohérence d'appairage, échec local), ou **perte réseau**. Seule la perte réseau d'une session *déjà établie* déclenche la reconnexion ; un premier échec de connexion est rapporté immédiatement, comme avant.

Flux de reprise :

1. La politique pure (`crates/core/src/reconnect.rs`, testée unitairement) accorde des délais de backoff exponentiel (1 s → ×2 → plafond 30 s, jitter ±20 % déterministe par graine) dans une fenêtre totale d'indisponibilité de 5 minutes ; une session restée stable ≥ 60 s réinitialise entièrement la fenêtre et les délais.
2. Entre les tentatives, le superviseur coupe les files d'entrée : tout événement arrivé pendant la coupure est **abandonné** (purge), jamais rejoué. La nouvelle session commence par un `ReleaseAll` ; les manettes renvoient des instantanés complets ; la vidéo repart d'une image clé demandée dès la reprise (le client démarre toujours en attente d'image clé).
3. La tentative rejoue le plan d'origine : connexion directe, ou rendez-vous relais avec le **même code de session** — côté relais, le client reprend son emplacement par son empreinte (voir ci-dessus) et se re-`Bind` depuis son nouveau socket QUIC ; côté hôte, la boucle d'acceptation n'a jamais cessé d'écouter et le verrou « une session à la fois » est libéré à la fin de chaque session.
4. L'authentification est celle d'une connexion ordinaire : appareil connu épinglé (client) et de confiance (hôte) → aucune cérémonie ; un appareil qui s'était appairé pendant la tentative précédente est épinglé par le superviseur pour les suivantes. Cas transitoire assumé : l'hôte peut ne pas avoir encore détecté la mort de l'ancienne session (timeout d'inactivité QUIC de 10 s) et refuser la première tentative par `Busy` — ce refus est classé « perte » et retenté, pas fatal.
5. L'utilisateur peut annuler à tout moment : la déconnexion interrompt immédiatement un backoff en cours. L'UI reçoit `Reconnecting{tentative, délai, raison}` (bandeau sur la session gelée, qui n'est pas détruite) puis `Reconnected` juste après le `Connected` de la nouvelle session ; un seul `Disconnected` final est émis, quand tout est vraiment terminé.

**État de validation** : politique de backoff testée unitairement (6 tests) et logique de table du relais étendue testée (reprise d'emplacement) ; l'orchestration compile et ses chemins non réseau sont relus, mais **aucune reconnexion réelle n'a été exercée** — ni en boucle locale (UDP bloqué dans la VM du 2027-01-01) ni entre deux PC. Validation à faire : couper le réseau (ou le processus hôte) en pleine session, en direct et en relayé, et vérifier reprise, purge des entrées et abandon après 5 minutes.

## Pipeline vidéo (état actuel)

```
Hôte : DXGI AcquireNextFrame → copie GPU→staging → Map → BGRA (CPU)
       → [si le client borne la résolution : réduction bilinéaire BGRA côté hôte]
       → encodeur matériel Media Foundation (BGRA→NV12) ou, en repli, BGRA→I420 → OpenH264 (logiciel)
       → fragments → datagrammes QUIC
Client : datagrammes → réassemblage → file bornée (3) → décodeur matériel Media Foundation (D3D11/DXVA)
       ou OpenH264 → RGBA → SharedPixelBuffer → Slint
```

- **Cadence** : thread `rs-host-video` cadencé au fps négocié (≤ fréquence de l'écran). À chaque échéance, la dernière image disponible est encodée ; une image arrivée trop tôt reste « en attente » et n'est jamais perdue, donc l'état final du bureau est toujours transmis.
- **Images clés** uniquement à la demande (début, perte, erreur de décodage, changement de résolution) : pas d'IDR périodique qui provoquerait des pics de débit.
- **Changement de résolution** : détecté à la capture → `SessionChanged` + image clé.
- **Perte d'accès** (UAC, écran verrouillé, changement de mode) : la duplication est recréée automatiquement.
- **Limites connues** : copie GPU→CPU (la conversion BGRA→NV12 de l'encodeur matériel est aussi faite sur CPU), mise à l'échelle éventuelle sur CPU, curseur distant non incrusté (le curseur local est visible), HDR non pris en charge. Matériel validé sur Intel Iris Xe seulement ; NVIDIA/AMD passent par leur MFT Media Foundation mais n'ont pas été testés.

**Cible** (phases 3/6) : texture DXGI → encodeur matériel sans passage par le CPU ; affichage par texture partagée.

## Entrées

- Client : clavier capturé par hook `WH_KEYBOARD_LL` **uniquement** quand une fenêtre RustStream est au premier plan et qu'une session est active ; codes matériels (set 1) transmis, donc la disposition du clavier distant s'applique. Ctrl+Alt+Maj+Q rend le clavier au poste local. Souris en coordonnées absolues normalisées (0–65535) sur l'image affichée.
- Hôte : `SendInput` ; les coordonnées absolues sont projetées sur l'écran diffusé dans le bureau virtuel. L'injecteur mémorise touches et boutons enfoncés et les relâche tous à la déconnexion, en cas d'erreur ou sur `ReleaseAll`.
- Limites Windows respectées (jamais contournées) : bureau sécurisé (UAC, Ctrl+Alt+Suppr, écran de verrouillage) et UIPI (fenêtres d'intégrité supérieure).

## Sécurité

Voir [SECURITY.md](SECURITY.md).

## Redirection USB — reportée après la 1.0 (audit phase 4, 2027-01-01)

Décision : pas de redirection USB généraliste dans la 1.0. L'audit complet est dans [docs/validation/AUDIT-USB.md](docs/validation/AUDIT-USB.md) ; en résumé, faire apparaître chez l'hôte un périphérique branché chez le client exige un pilote noyau VHCI côté hôte, Windows n'en fournit pas, et le projet ne peut pas signer le sien (certificat EV réservé aux organisations). Le seul VHCI libre signé et maintenu (usbip-win2) reste un pilote noyau tiers au profil de risque documenté, et le couple Windows ↔ Windows avec usbipd-win n'est validé par aucun des deux projets.

Voie future consignée (post-1.0, en opt-in explicite, pilotes installés par l'utilisateur, jamais par RustStream) : 1. détection d'usbipd-win côté client (export) et d'usbip-win2 côté hôte (attache) ; 2. transport USB/IP **encapsulé dans la connexion QUIC authentifiée** (jamais de serveur USB/IP exposé) ; 3. orchestration de l'attache/détache par RustStream, libération et restauration du périphérique en fin de session. Préalables : validation du couple sur deux PC physiques et documentation des risques (SECURITY.md).
