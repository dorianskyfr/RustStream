# Grille de résultats — premier essai entre deux PC physiques

À remplir pendant la session décrite dans
[PROCEDURE-DEUX-PC.md](PROCEDURE-DEUX-PC.md). Les critères sont définis
**avant** l'essai, à partir des seules mesures existantes (boucle locale,
Intel Iris Xe, BENCHMARKS.md) : en filaire 1080p matériel, la boucle locale
atteint 59,8 i/s décodées et un capture→décodé p50 de 20,76 ms dans la
meilleure paire, mais varie fortement (37,6 i/s dans l'autre paire). Les
seuils ci-dessous sont donc fixés **sous** ces valeurs : ce sont des critères
de premier essai, pas des garanties du produit.

## Contexte de la session (à remplir)

| Champ | Valeur |
|---|---|
| Date | |
| Commit / build des deux côtés | |
| PC hôte (machine, GPU, écran, résolution) | |
| PC client (machine, GPU) | |
| Encodeur annoncé côté hôte (nom exact) | |
| Décodeur annoncé côté client (nom exact) | |
| Réseau filaire (routeur/box, débit des liens) | |
| Réseau Wi-Fi (norme, bande) | |

## Mesures à relever

Les statistiques affichées par le client (`SessionStats`) et l'hôte
(`HostStats`, ~1/s) donnent : fps réels, débit (Mbit/s), RTT QUIC (ms),
images abandonnées, décodage p50, encodage p50 (rapporté par l'hôte).
Le « capture → décodé » (`end_to_end_us`) **n'est pas comparable entre deux
PC** sans horloges synchronisées : le relever seulement si les deux PC sont
synchronisés (même source NTP) et le signaler, sinon relever le RTT à la
place. Les demandes d'image clé ne sont pas comptées dans les statistiques
actuelles : les relever depuis les journaux (`logs.txt`, niveau `info`),
sinon noter « non relevé ».

## Scénarios

| # | Scénario | Mesures attendues | Critère de réussite (défini à l'avance) | Résultat observé | Verdict |
|---|---|---|---|---|---|
| 1 | Bureau statique (filaire, 1080p, matériel) | i/s décodées, débit, RTT, images abandonnées | ≥ 55 i/s décodées sur 60 s ; RTT < 5 ms ; aucune image abandonnée en régime établi | | |
| 2 | Vidéo YouTube plein écran (filaire) | i/s décodées, débit, images abandonnées, décodage p50 | ≥ 50 i/s décodées en moyenne ; pas de gel > 1 s ; retour propre en sortie de plein écran | | |
| 3 | Jeu rapide (filaire) | i/s décodées, RTT, ressenti souris, images abandonnées | ≥ 50 i/s décodées ; aucun écart visible entre mouvement de souris et pointeur distant (hors absence connue du curseur incrusté, voir risques) ; aucune touche bloquée | | |
| 4 | Jeu lent / stratégie (filaire) | i/s décodées, lisibilité du texte, débit | Image nette à l'arrêt (texte lisible comme en local) ; ≥ 30 i/s en défilement | | |
| 5 | Changement de résolution en session | Délai de reprise, nouvelle résolution affichée | Session ininterrompue ; image à la nouvelle résolution en < 5 s ; entrées toujours alignées après le changement | | |
| 6 | Écran pivoté portrait (90° ou 270°) | Orientation de l'image, clics aux 4 coins | Image droite (non pivotée) côté client ; les clics aux 4 coins tombent au bon endroit à ~1 cm près | | |
| 7 | Verrouillage / UAC et retour | Comportement pendant le bureau sécurisé, délai de reprise | Perte d'image pendant le verrouillage acceptée (limite Windows) ; reprise automatique < 10 s après réouverture, sans relancer la session | | |
| 8 | Déconnexion / reconnexion | Touches après fermeture brutale, ré-appairage ou non | Aucune touche ni bouton bloqué côté hôte après fermeture du client ; reconnexion **sans** nouvel appairage, session active en < 10 s | | |
| 9 | Wi-Fi (bureau + vidéo) | i/s décodées, RTT, images abandonnées | ≥ 30 i/s décodées en bureau ; vidéo sans gel > 2 s ; aucune déconnexion sur 5 min | | |
| 10 | Session longue 15 min (réseau au choix, le noter) | Dérive des fps/débit entre la 1re et la 15e minute, mémoire des deux processus | Aucune déconnexion ; fps de la dernière minute ≥ 80 % de ceux de la première ; pas de croissance mémoire continue visible au Gestionnaire des tâches | | |
| 11 | Validation MFT NVIDIA (PC RTX 3070, boucle locale sur ce PC) | Nom exact du MFT, encodage p50/p95, i/s décodées (`bench-loopback --encoder hardware`, voir procédure §3) | Le benchmark `hardware` réussit et affiche un MFT NVIDIA ; aucun `warn` de repli OpenH264 en `--encoder auto` | | |

## Risques à observer en priorité

1. **Pare-feu Windows / découverte LAN qui échoue.** Le scénario le plus
   probable d'échec dès la première minute : profil réseau Public, ou
   `ruststream.exe` non autorisé, et l'hôte n'apparaît jamais dans la liste
   (balises UDP broadcast, port 47801). Repli prévu et suffisant : ajout
   manuel par adresse IP (procédure §6) — la découverte n'est qu'un indice,
   l'appairage SAS authentifie l'hôte de toute façon. Noter si le repli a
   été nécessaire : c'est un résultat en soi.
2. **MTU QUIC sur Wi-Fi.** La vidéo part en datagrammes QUIC non fiables ;
   un MTU réduit ou fragmenté sur le chemin Wi-Fi peut se traduire par des
   pertes et des images abandonnées sans erreur visible. Si le scénario 9
   dégrade fortement alors que le filaire est propre, relever les compteurs
   d'images abandonnées et de paquets perdus avant toute autre hypothèse.
3. **Horloges et certificats.** L'identité est un certificat auto-signé
   épinglé par empreinte (pas de chaîne de confiance, pas de date
   d'expiration vérifiée par une autorité) : un refus d'appairage ne vient
   donc pas d'un certificat « expiré », mais les mesures de latence
   capture→décodé, elles, dépendent des horloges des deux PC. Si les
   horloges diffèrent, ces mesures sont fausses — ne pas les reporter.
4. **Dérive / absence du curseur distant — observation attendue, pas un
   échec surprise.** Le curseur de l'hôte n'est **pas incrusté** dans le
   flux (non implémenté) : le client voit son curseur local, et les jeux qui
   dessinent leur propre curseur ou le masquent peuvent sembler « sans
   pointeur ». Le noter dans les scénarios 3 et 4 comme limitation connue,
   et ne juger la correspondance souris que sur l'effet des clics, pas sur
   un pointeur distant inexistant.
5. **Bureau sécurisé (UAC, écran de verrouillage).** Inaccessible par
   conception (limite Windows respectée, jamais contournée) : l'image se
   fige ou se perd pendant l'invite, la capture se recrée au retour. Un
   échec du scénario 7 n'est réel que si la reprise automatique ne se fait
   pas.
6. **Repli logiciel passé inaperçu.** Si le MFT matériel n'est pas
   sélectionné, la session fonctionne quand même en OpenH264 (plus lente),
   avec seulement un `warn` dans les journaux. Toujours relever le nom exact
   de l'encodeur (§ Contexte) avant de juger les fps : des chiffres
   « logiciels » ne doivent pas être attribués au matériel, ni l'inverse.

## Synthèse (à remplir après la session)

| Question | Réponse |
|---|---|
| La phase 2 est-elle validée entre deux PC physiques ? (oui / partiellement / non, et quels scénarios manquent) | |
| Écarts majeurs par rapport à la boucle locale | |
| Problèmes à corriger avant tout nouvel essai (ordre de priorité) | |
| Dossiers de collecte conservés (chemins hôte et client) | |
