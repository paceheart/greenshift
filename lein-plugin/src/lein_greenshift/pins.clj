(ns lein-greenshift.pins
  "The greenshift releases this plugin can install, and the SHA-256 of
  each release binary, by Rust target. A binary is run only if it matches
  the checksum pinned here, so a release asset replaced after the fact
  fails closed rather than running.

  scripts/bump-greenshift.sh adds a release here and makes it the
  default; keep one release a line, below the marker, for it to find.")

(def default-version
  "The release `lein greenshift` runs unless the project asks for another."
  "0.7.0")

(def checksums
  "{version {target sha256}}."
  {;; @pins@ (scripts/bump-greenshift.sh adds releases below this line)
   "0.7.0" {"x86_64-unknown-linux-musl" "307836a39f27158b68ff8934d8dbc8814e58e4cb28168c78f7dbd63710dbdf41"}
   })
