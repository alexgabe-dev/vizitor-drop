# vizitor feltöltő

Kis asztali kapszula a képernyő alján. Ráhúzod a fájlokat, és felmennek a
[vizitor tárhely](https://tarhely.vizitor.hu) Saját meghajtójára, „Új” jelöléssel.
A rendszerezés a webes felületen történik.

- **Ráhúzás:** fájlok és mappák (a mappák tartalma kerül fel, a rejtett fájlok nélkül).
- **Kattintás:** fájlválasztó. Feltöltés után a kattintás megnyitja a tárhelyet.
- **Jobb klikk vagy menüsor-ikon:** tárhely megnyitása, a kapszula helye (bal, közép, jobb),
  indítás bejelentkezéskor, ki- és bejelentkezés.
- **Parancssorból:** `vizitor-feltolto fájl1 fájl2…`. Ha már fut, a futó példány tölti fel.

## Bejelentkezés

Első indításkor a böngészőben jóvá kell hagyni a tulajdonosi jelszóval (és ha be van
kapcsolva, a második lépéssel). Az app a jelszót nem látja. Csak feltöltési jogot kap:
a meglévő fájlokat nem látja, nem módosíthatja. A kapcsolat a tárhely Napló oldalán,
a bejelentkezett eszközök között „Asztali feltöltő” néven látszik, és ott megszüntethető.
A frissítő token macOS-en a Kulcskarikába, Windowson a Hitelesítőadat-kezelőbe kerül.

A tárhely backendjén `MCP_ENABLED=true` kell (ugyanaz az OAuth-szerver szolgálja ki,
mint az MI-csatlakozót).

## Fejlesztés

Rust (Tauri 2). A felület a `ui/` mappában van: sima HTML, CSS és JS, build lépés nélkül.

```bash
cargo install tauri-cli --version '^2' --locked
cargo tauri dev
```

Másik szerverrel: `VIZITOR_API=http://127.0.0.1:3001 cargo tauri dev`.

Telepítőcsomag:

```bash
cargo tauri build                                   # Windows: .exe telepítő
cargo tauri build --target universal-apple-darwin   # macOS: .dmg (Apple Silicon + Intel)
```

GitHubon az **Actions → build → Run workflow** mindkettőt elkészíti, `v*` címkénél magától is.
A csomag nincs aláírva: macOS-en első alkalommal jobb klikk → Megnyitás, Windowson
„További információ” → „Futtatás mindenképp”.

## Felépítés

| Fájl | Szerep |
| --- | --- |
| `src-tauri/src/lib.rs` | Ablak, menü, tálcaikon, parancsok a felülethez |
| `src-tauri/src/auth.rs` | OAuth (PKCE, loopback), tokenfrissítés, tárolás |
| `src-tauri/src/upload.rs` | Feltöltési sor: darabolás, SHA-256, újrapróbálás |
| `ui/` | A kapszula és az animációk |

Az ablak szélesebb a kapszulánál. Az átlátszó részén a kattintás és a ráhúzás átmegy
az alatta lévő asztalra: az app az egérmutatót figyeli, és csak a kapszula felett veszi át.
