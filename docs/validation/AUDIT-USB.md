# Audit USB — phase 4 (décision pour la 1.0)

Établi le 2027-01-01, par lecture des documents du dépôt (README.md,
ARCHITECTURE.md, SECURITY.md, PROGRESS.md, docs/LICENSES.md) et vérification
des sources externes citées en fin de document (consultées le même jour).
Aucun code n'a été écrit pour cet audit : c'est un document décisionnel.

**Verdict : recommandation (c) — la redirection USB généraliste est reportée
après la 1.0.** Elle est retirée de la promesse des documents (README,
ARCHITECTURE, PROGRESS mis à jour avec le présent audit), le besoin est
consigné ci-dessous, et la voie d'implémentation future est identifiée
(interopérabilité avec des outils externes, §5). Les options (a) et (b) sont
examinées et écartées pour la 1.0 aux §3.4 et §3.5, sur faits.

## 1. Sens du besoin — cadrage confirmé

Dans RustStream, l'**hôte** est la machine contrôlée (elle capture l'écran et
reçoit les entrées) et le **client** est la machine de l'opérateur (README.md,
ARCHITECTURE.md). La redirection utile est donc :

> un périphérique USB branché chez le **client** doit apparaître comme
> périphérique local chez l'**hôte** (dongle de licence, clé de sécurité,
> volant ou périphérique spécialisé, clé de stockage…), pendant la session.

Le sens inverse (un périphérique de l'hôte utilisé par le client) n'a pas
d'objet : l'hôte possède déjà ses périphériques. Le cadrage de la mission est
confirmé, et il est le plus défavorable des deux : c'est le côté **hôte** —
la machine distante, souvent sans personne devant — qui devrait énumérer un
périphérique virtuel.

## 2. Le point dur : côté hôte, il faut un pilote noyau VHCI

Pour qu'un périphérique réseau « apparaisse » sous Windows (Gestionnaire de
périphériques, pilotes du constructeur, applications non modifiées), il faut
un pilote de contrôleur hôte USB virtuel (VHCI) **en mode noyau** sur la
machine qui reçoit. Faits établis :

- **Windows ne fournit aucun client USB/IP intégré.** Le seul scénario
  USB/IP documenté par Microsoft est l'attache vers WSL 2 ou des invités
  Linux — c'est alors le noyau Linux (module `vhci-hcd`) qui énumère, pas
  Windows. Le README d'usbipd-win le dit explicitement : des outils clients
  existent pour d'autres systèmes, « y compris Microsoft Windows, mais pas
  dans le cadre de ce projet ». Toutes les voies d'attache sous Windows
  passent par un pilote tiers.
- **Écrire le nôtre est impossible à distribuer aujourd'hui.** Depuis
  Windows 10 1607, un pilote noyau distribué publiquement doit être signé
  par Microsoft via le Partner Center (signature par attestation ou WHQL),
  ce qui exige un certificat de signature de code **EV**, délivré uniquement
  à des **organisations** (quelques centaines de dollars par an, jeton
  matériel, programme Hardware Developer). Le projet est porté par une
  personne physique : pas de certificat EV accessible, donc pas de pilote
  signable — sans même parler du coût de développement WDK, de la surface
  de bogues noyau et de la maintenance à chaque version de Windows.
- **Le mode test n'est pas une voie.** Les pilotes signés par certificat de
  test exigent `bcdedit /set testsigning on`, ce que SECURITY.md interdit
  déjà (« jamais de désactivation de Secure Boot ni de la signature des
  pilotes »).

Conséquence : toute redirection généraliste pour la 1.0 dépendrait du
pilote noyau d'un tiers, installé sur la machine hôte. C'est ce fait, et
lui seul, qui structure tout le reste de l'audit.

## 3. État des voies

### 3.1 Côté client (export) : usbipd-win — sain, mais moitié du chemin

- Projet libre **GPL-3.0**, activement maintenu (version 5.3.0, octobre
  2025), installateur MSI signé, documenté par Microsoft Learn pour WSL.
- C'est un **serveur** USB/IP : il exporte les périphériques de la machine
  Windows où il tourne (service + CLI, `bind` en administrateur). Ses
  clients documentés sont Linux (WSL, invités Hyper-V, `usbip` distant).
- Installé, il crée une règle de pare-feu autorisant **tous les sous-réseaux
  locaux** à joindre son service (documentation Microsoft) : pendant un
  partage, le périphérique est exposé au LAN entier, pas au seul pair
  RustStream. Le protocole USB/IP n'a ni authentification ni chiffrement
  propres — c'est exactement le « serveur USB/IP exposé » que
  l'architecture actuelle s'interdit.
- Pour RustStream, il couvrirait l'export côté client — à condition que
  l'utilisateur l'installe lui-même (voir licences, §4).

### 3.2 Côté hôte (attache) : usbip-win2 — le seul VHCI libre signé, avec des risques noyau documentés

- Projet libre **BSD-2-Clause**, activement maintenu (42 versions
  publiées) : pilote client USB/IP pour Windows bâti sur UDE (USB Device
  Emulation), plus un pilote **filtre supérieur** compagnon
  (`usbip2_filter`). Ses versions x64 récentes sont **certifiées WHLK ou
  signées par attestation** grâce à l'Open Source Codesigning Initiative :
  plus besoin du mode test pour ces versions.
- Mais son propre README impose de **créer un point de restauration** avant
  installation, prévient que **tous les hubs USB 3.0 sont redémarrés**
  pendant l'installation (tous les périphériques USB s'arrêtent
  brièvement), et contient une section « Déboguer un BSOD ». Ses notes de
  version ont déjà porté, pour l'une d'elles, l'avertissement explicite
  qu'elle contenait un bogue pouvant causer **corruption mémoire et
  écran bleu**, avec conseil d'utiliser la version précédente.
- Projet à **mainteneur unique**. Ses configurations documentées et
  testées sont des **serveurs USB/IP Linux** (noyaux 4.19 à 7.0) ; de son
  côté, usbipd-win documente des **clients Linux**. Le couple
  Windows ↔ Windows (usbipd-win d'un côté, usbip-win2 de l'autre) dont
  RustStream aurait besoin n'est la configuration de référence d'**aucun
  des deux projets**.
- Le précédent ViGEmBus (phase 3) ne le couvre pas : ViGEmBus est un
  pilote de bus étroit, très largement déployé, pour une seule classe
  (manettes virtuelles), installé par l'utilisateur ; usbip-win2 est un
  contrôleur USB généraliste avec pilote filtre sur les périphériques —
  un profil de risque d'un autre ordre, sur la machine distante.

### 3.3 Pilote maison

Écartée au §2 : pas de certificat EV accessible à une personne physique,
donc pas de signature Microsoft possible ; s'ajoutent le développement
WDK, la responsabilité en cas d'écran bleu chez les utilisateurs et la
maintenance continue. Hors périmètre d'un projet libre de cette taille,
pour la 1.0 comme à moyen terme prévisible.

### 3.4 Option (a) — interopérabilité généraliste dès la 1.0 : assemblable, non promissable

La chaîne existerait sans écrire de pilote : usbipd-win installé par
l'utilisateur sur le client (export), usbip-win2 installé par
l'utilisateur sur l'hôte (attache), RustStream se bornant à détecter les
deux outils, tunneliser le flux USB/IP dans sa connexion QUIC
authentifiée et orchestrer attache/détache. Elle est écartée **pour la
1.0**, pour quatre raisons de fait :

1. Le couple Windows ↔ Windows n'est validé par aucun des deux projets
   (§3.1, §3.2), et RustStream n'a encore validé **aucune session entre
   deux PC physiques**, même en vidéo seule (PROGRESS.md). Promettre en
   1.0 une combinaison tierce non validée, par-dessus un socle non
   validé, contredit la règle du projet : rien n'est déclaré fait sans
   preuve.
2. Le maillon hôte est un pilote noyau au profil de risque documenté au
   §3.2 (redémarrage des hubs, filtre, avertissement BSOD passé). Le
   « bénir » comme composant de la 1.0 engage le support du projet sur
   des écrans bleus qu'il ne contrôle pas — et SECURITY.md classe ce
   type de pilote comme expérimental, à ne pas installer
   automatiquement ; l'opt-in ne supprime pas le risque, il le déplace
   sur l'utilisateur le moins à même de le juger (celui de la machine
   distante).
3. Tunneliser ne ferme pas l'exposition LAN d'usbipd-win (§3.1) : son
   service resterait joignable par tout le sous-réseau pendant le
   partage, en clair et sans authentification.
4. Les classes que les utilisateurs attendent le plus du généraliste
   (webcams, audio USB — transferts isochrones) sont historiquement les
   moins fiables sur USB/IP, surtout hors LAN filaire ; le bénéfice réel
   se concentrerait sur les transferts bulk/interrupt (stockage, dongles,
   série), un besoin étroit (§3.6).

### 3.5 Option (b) — sous-ensembles par classe sans pilote noyau : rien de réel ne subsiste

| Classe | Besoin réel | Sans pilote noyau ? | Verdict |
|---|---|---|---|
| HID clavier / souris / manettes | Jouer et contrôler | Oui — **déjà livré** (phase 3 : `SendInput`, manettes via ViGEmBus installé par l'utilisateur) | Déjà couvert, hors phase 4 |
| Audio | Son du système hôte → client | Oui — **déjà livré** (phase 3 : WASAPI + Opus) | Déjà couvert |
| Stockage (clé, disque) | Accéder aux **fichiers**, pas au périphérique bloc | Windows le fait déjà (partage SMB) ; un transfert de fichiers dans RustStream serait une fonction « fichiers », pas de la redirection USB | Hors phase 4 ; remplissage ici |
| Série (adaptateurs USB-série, débogage embarqué) | Les applications hôtes ouvrent des **ports COM** | Le flux d'octets se transférerait, mais présenter un port COM exige un pilote série virtuel (noyau) ; sans lui, seul RustStream consommerait le flux | Remplissage en l'état ; le cas réel exige le généraliste |
| HID spécialisés (volants, HOTAS, tablettes avec pilotes constructeur) | Le vrai périphérique, avec son pilote | Non : c'est précisément le généraliste | Dépend de (a) |
| Dongles de licence, clés de sécurité | Le vrai périphérique | Non | Dépend de (a) — cas emblématique du besoin |
| Webcam UVC du client | Voir l'opérateur | Une fonction « caméra » (capture + second flux vidéo) serait possible, mais ce n'est pas de la redirection USB | Hors phase 4 |

Conclusion du tableau : tout ce qui est faisable sans pilote noyau est
déjà livré ou n'est pas de la redirection USB. L'option (b) ne produit
aucune fonction nouvelle et honnête pour la 1.0.

### 3.6 Positionnement : le généraliste est un produit en soi

- **Parsec** — correction d'une idée reçue : Parsec *a* développé son
  propre pilote USB virtuel propriétaire, mais limité à des **classes
  choisies** (manettes Xbox/DualShock/DualSense, microphone, tablette,
  YubiKey — voir sa matrice de fonctionnalités officielle). Ce n'est pas
  un passthrough USB généraliste : les périphériques spécialisés avec
  pilotes constructeur (volants notamment) y échouent, et les utilisateurs
  concernés font tourner un produit USB-sur-IP **à côté** de Parsec.
  Parsec est une entreprise financée qui maintient un pilote noyau
  signé ; et même elle n'a pas fait le généraliste. RustStream couvre
  déjà, sans VHCI, l'essentiel de ce périmètre choisi (manettes, audio,
  clavier/souris).
- **VirtualHere** (et consorts FlexiHub, USB Network Gate) : le produit
  dédié, propriétaire, avec pilote signé maintenu commercialement —
  client gratuit, serveur à 49 $ en licence perpétuelle par machine
  (grille publique actuelle), essai limité à un périphérique. Un
  utilisateur qui a besoin du généraliste **aujourd'hui** peut le faire
  tourner en parallèle de RustStream ; c'est la recommandation à lui
  faire, plutôt qu'une promesse du projet.

## 4. Contraintes du projet

- **SECURITY.md** : « aucun pilote expérimental installé
  automatiquement, consentement explicite, risques d'écran bleu
  documentés », jamais de désactivation de Secure Boot ni de la
  signature des pilotes. L'option (a) respecterait la lettre (installa
...[truncated 2770 chars]