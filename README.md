# SynoFile

A modern file manager for the shared folders of a Synology NAS, as a DSM 7
package: dark or light, keyboard first, with tabs, a dual pane, the icons and
colours of [eza](https://github.com/eza-community/eza), archives you can walk
into, and a transfer dialog that shows what a copy is really doing.

It opens from DSM's main menu, uses the DSM login and is reserved to the
`administrators` group. Every operation runs **as the DSM user who asked**,
so what it creates is that user's, and like File Station an administrator
may read, write and delete anywhere in the shared folders.
Ten languages, following DSM.

![A shared folder in the list view: eza's icons and colours, folders first](docs/img/list.png)

## Highlights

- **Transfers you can watch.** One dialog for copies, moves, deletions,
  archives and uploads: a speed chart, current, average and peak speed, time
  left, the file in flight, conflicts side by side, pause, cancel and a speed
  limit that changes while it runs. Transfers run on the NAS and go on when
  the browser closes; while they run, or wait paused, an icon in DSM's
  taskbar shows their progress, a click away from their dialog.
- **Copies that cannot half-fail.** Data goes to a hidden `.name.synofile-part`
  renamed into place when complete; inside one btrfs volume a copy is an
  instant **reflink**; an optional xxHash3 check reads every file back. A
  destination you cannot write to fails at once with the reason; cancelling
  leaves nothing behind. If the package restarts mid-transfer, the job comes
  back as interrupted, with **Retry**; files from 64 MB up **resume** from where
  they were, after the part already copied has been checked against the disk
  (for a copy to a server only its last 64 MB: for certainty use the copy
  with verification; a move checks it all before the original goes). An unfinished file waits for a week, or until you remove it.
- **Archives open like folders.** zip, 7z, rar, tar and tar.gz/bz2/xz/zst, iso:
  walk in, preview or download a file, copy items out (only those are
  extracted). Space shows the contents at a glance. Compress to zip,
  7z, tar.gz or tar.xz; extract password-protected archives too.
- **Space analysis.** Right-click a folder or a shared folder: rings around
  it show what takes up the room, level by level, as KDE's Filelight does.
  The NAS reads the folders with several threads at once; Synology's own
  folders, snapshots and the recycle bin are left out.
- **SMB and SFTP servers.** Add a Windows or Samba share, another Synology
  or any SSH server under Connections, with a name of your choice. A bare host
  (`\\srv03`) lists its shared folders; domain, user and password for SMB,
  a password, SynoFile's own key or one of yours for SFTP. Browse, preview, upload, download,
  rename, and copy or move both ways with the same transfer dialog.
- **DSM's own Recycle Bin.** Deleting hands items to DSM's `synorecycle`, so
  they land in `#recycle` exactly as File Station puts them there.
- **eza in the browser.** The list looks like `eza -l`: icons and colours for
  every file type and well-known name, coloured permissions, sizes and dates.
  Each part can be switched off.
- **Find things fast.** A ranked fuzzy filter of the folder as you type (`/`),
  and a search through subfolders by words or a glob (`*.mkv`, Ctrl+F).
- **Tools of a power file manager**: rename many items
  at once with a preview (F2); folders that open in place in the details
  view (→ / ←); a flat view of every file under a folder
  (Ctrl+Shift+F); select by pattern (`+` / `-`) or the differences between
  the two panes; undo (Ctrl+Z) and redo (Ctrl+Y) of renames, new folders, moves
  and copies;
  a folder tree in the sidebar; checksums (SHA-256, SHA-1, MD5, XXH128) in
  the info panel; a duplicate finder by contents; and synchronization of
  the two panes' folders (update, mirror or both ways), by date and size or by
  contents, also with a folder of an SMB or SFTP server, with every change
  shown first and what is replaced or removed on the NAS kept in the Recycle
  Bin (a server has none).
- **Quick look** (Space): images with zoom and pan, **HEIC/HEIF photos**
  (decoded in the browser, the NAS does no work), video, audio, PDF, text.
- **A text editor in micro's manner** (F4, or Edit in the right-click menu):
  line numbers apart from the text, micro's syntax colours and keys
  (Ctrl+S, Ctrl+Q, Ctrl+F…) and a toolbar for the mouse. Saving keeps the
  file's permissions, owner and line endings, and refuses to overwrite a
  file that changed meanwhile. On the NAS and on SMB and SFTP servers.
- **Tabs and dual pane.** Ctrl+T, Ctrl+W, Ctrl+Shift+T to reopen; F3 splits,
  F5 and F6 copy and move to the other pane. Drag and drop moves within a
  shared folder and copies across them; Ctrl copies, Shift moves, Alt asks.
- **Uploads** of files and whole folders that resume after a network error;
  downloads of folders and selections as a `.zip` stream.
- **Made to fit.** The volumes show their Storage Manager names and can be
  reordered; favourites, hidden files (Ctrl+H), view and sort remembered for
  each folder, where it opens, where new tabs open, single or double click,
  Vim keys. Any folder can get an icon and a colour of your choice (click the
  icon in the info panel), for itself or for every folder of that name, and
  a shared folder's description and permissions (users and groups, and DSM's
  advanced settings) can be changed from its right-click menu.
- **USB drives.** An eject button beside a USB, SD or eSATA shared folder and
  the favourites inside it, the same as DSM's External Devices, and one at the
  end of a copy to such a drive.
- **In a window or a tab of its own.** A button opens SynoFile in a browser
  window of its own. In DSM's Login Portal (Control Panel > Login Portal >
  Applications) SynoFile can get an alias (`https://nas/synofile/`), its own
  ports or a domain, behind DSM's login page, like File Station: easy to put
  behind a reverse proxy.

<p align="center">
  <img src="docs/img/transfer.png" alt="A copy with its speed chart" width="49%">
  <img src="docs/img/conflict.png" alt="A conflict waiting for an answer" width="49%">
</p>
<p align="center">
  <img src="docs/img/archive.png" alt="Inside a zip archive, opened like a folder" width="49%">
  <img src="docs/img/grid.png" alt="The grid with thumbnails, and the info panel" width="49%">
</p>
<p align="center">
  <img src="docs/img/space.png" alt="Space analysis of a laptop backup" width="49%">
  <img src="docs/img/light.png" alt="The dual pane in the light theme" width="49%">
</p>

*A copy with its speed chart; a conflict; inside a zip archive; the grid with
the info panel; space analysis; the dual pane in the light theme.*

*Made-up data: `tools/screenshots.sh` takes the screenshots again.*

## Install

**From Package Center**, through Dave Russell's
[007revad package source](https://github.com/007revad/Synology_package_source),
which also brings the updates:

1. Package Center > Settings > Package Sources > Add.
2. Name `007revad`, location `https://spkrepo.007daver.workers.dev/`, then OK.
3. Community, on the left: install SynoFile.

**By hand:** take `synofile-<version>.spk` from the
[releases](https://github.com/rylos/synofile/releases), or build it with
`./build.sh` (Rust with the `x86_64-unknown-linux-musl` target). Then, on the
NAS (x86_64, DSM 7):

```sh
scp -O synofile-*.spk admin@nas:
ssh admin@nas 'sudo /usr/syno/bin/synopkg install synofile-*.spk'
```

Package Center's *Manual install* works too. Nothing else to run: since
0.8.15 the package gives itself its permissions while it installs (see below).
Should that ever fail, the interface says so and gives the fallback command,
`sudo /var/packages/synofile/target/bin/synofile setup` followed by
`sudo /usr/syno/bin/synopkg restart synofile`. An upgrade restarts the
package: running transfers come back as interrupted.
`curl -s http://127.0.0.1:5000/webman/3rdparty/synofile/api.cgi/health`
on the NAS tells whether the permissions are there and the transfer service
is up.

## How it works

- DSM's web server runs `ui/api.cgi` per request as the package's
  unprivileged user. The static Rust binary asks DSM's `authenticate.cgi` who
  is logged in, refuses anyone outside `administrators`, then **becomes that
  user** (groups, gid, uid, `no_new_privs`) before it touches a file. The
  user keeps only an administrator's capabilities: `CAP_DAC_READ_SEARCH`,
  `CAP_DAC_OVERRIDE` and `CAP_FOWNER`. So, as in File Station, an
  administrator can open, change and delete what file permissions would
  refuse (a backup owned by another machine's uid, a USB disk formatted on a
  PC); new files still belong to the user, owners never change, and
  read-only snapshots and mounts stay read-only.
- That takes `CAP_SETUID`, `CAP_SETGID` and those three. DSM 7 refuses `capabilities` in
  third-party packages (error 319), so a small setuid-root helper
  (`spk/helper/synofile-helper.c`, by Dave Russell), declared in
  `conf/privilege` and run by `postinst`, writes the file capability. It runs
  nothing it is given: it copies `bin/synofile` and `bin/synofile-worker` to
  new root-owned files, checking their SHA-256 against the one compiled into
  it at build time, and only then sets the capability and renames them into
  place. `synofile setup`, as root, does the same by hand.
- `synofile daemon` keeps the transfers, reached over a Unix socket only the
  package can open. Each job runs in `synofile-worker`, already the user,
  reporting progress over a pipe. Unfinished jobs are journalled on disk.
- Archives are written by SynoFile's own streaming zip writer (deflate,
  zip64, UTF-8 names); listing and extraction use the NAS's 7-Zip, GNU tar
  and `unrar`, into a hidden folder first, then moved into place under the
  conflict rule. 7-Zip gets passwords on stdin, never on the command line.
- Connections are kept per user in the package's folder, readable by the
  package only, with the passwords encrypted (AES-256-GCM). SMB goes through
  the `smb` crate (signing and encryption) with SynoFile's own share listing;
  SFTP through `russh`, with the server's key pinned on first use.
- Every URL carries the build, so a page left open across an upgrade reloads
  itself.

## Languages

English, Italian, German, French, Spanish, Dutch, Portuguese (Portugal and
Brazil), Polish and Simplified Chinese, following DSM's language, English for
any other. Terms follow DSM's own translations (`docs/glossary.md`, shared with
[btrbk-nas](https://github.com/rylos/btrbk-nas)). The translations were not
reviewed by native speakers: corrections are welcome.

Strings are written in Italian in the code (`t("Nuova cartella")`,
`t!("italiano", "English")`); tables live in `ui/js/lang/<code>.js` and
`src/lang/<code>.json`.

```sh
tools/i18n-check.py --new sv   # a new language, from the English
tools/i18n-check.py            # what is missing, unused or with wrong placeholders
```

## Development

```sh
cargo build && tools/devserver.py --root /some/folder   # its subfolders play the shares
tools/screenshots.sh                                    # the README's screenshots, on made-up data
tools/gen-eza.py path/to/eza                            # regenerate eza's icons and colours
```

Debug builds honour `SYNOFILE_DEV_USER` instead of the DSM login.

## Credits

The look and the keyboard come from [flea](https://github.com/thisisgm/flea).
Icons and file-type tables come from eza (MIT / EUPL-1.2), the icon font is a
subset of the [Nerd Fonts](https://www.nerdfonts.com) symbols (MIT / OFL),
and the light theme is Tokyo Night Light.
The editor runs on [CodeMirror](https://codemirror.net) (MIT); its syntax colours come
from [micro](https://github.com/zyedidia/micro)'s syntax files (MIT).

## License

MIT. `ui/vendor/libheif` is [libheif-js](https://github.com/catdad-experiments/libheif-js)
(libheif and libde265 compiled to WebAssembly), LGPL-3.0, shipped unmodified.
