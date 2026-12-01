(ns lein-greenshift.core
  "Resolve, download, verify and run a greenshift binary.

  The model is `greenshift init`'s: a release is pinned by version and
  the SHA-256 of its binary, the checksum is pinned ahead of time (here,
  in lein-greenshift.pins), never fetched beside the binary, and a
  binary that does not match it is never installed or run."
  (:require [clojure.java.io :as io]
            [clojure.string :as str]
            [lein-greenshift.pins :as pins])
  (:import (java.io File IOException)
           (java.net HttpURLConnection URL)
           (java.nio.file AtomicMoveNotSupportedException CopyOption Files
                          StandardCopyOption)
           (java.security MessageDigest)))

(def release-base
  "Where release binaries are downloaded from, as release.yml publishes
  them: <base>/v<version>/greenshift-v<version>-<target>."
  "https://github.com/paceheart/greenshift/releases/download")

(defn fail
  "An error for the user: a message, and no stack trace."
  [msg & {:as data}]
  (throw (ex-info msg (assoc data :lein-greenshift/error true))))

;;; Platform

(defn target
  "The Rust target triple of the release binary for the JVM's os.name and
  os.arch, or nil when no release binary is built for it. The releases
  ship one static x86_64 Linux binary, which runs on any x86_64 Linux."
  [os-name os-arch]
  (let [os (str/lower-case (str os-name))
        arch (str/lower-case (str os-arch))]
    (cond
      (and (str/starts-with? os "linux") (#{"amd64" "x86_64"} arch))
      "x86_64-unknown-linux-musl")))

(defn current-target
  "The target for this JVM, or an error naming the platform."
  []
  (let [os (System/getProperty "os.name")
        arch (System/getProperty "os.arch")]
    (or (target os arch)
        (fail (str "lein-greenshift: no greenshift release binary for " os "/" arch
                   "; releases ship x86_64 Linux only. Build greenshift yourself"
                   " (cargo build --release) and set :greenshift {:path \"...\"}"
                   " in project.clj.")))))

;;; Versions and checksums

(defn normalize-version
  "\"0.7.0\" from \"0.7.0\" or \"v0.7.0\"; an error for anything that is
  not MAJOR.MINOR.PATCH, so a version can go into a path and a URL as is."
  [version]
  (let [v (str/replace-first (str version) #"^v" "")]
    (if (re-matches #"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)" v)
      v
      (fail (str "lein-greenshift: :version " (pr-str version)
                 " is not a release version such as \"" pins/default-version "\".")))))

(defn sha256-hex
  "The SHA-256 of a file, as lower-case hex."
  [file]
  (let [digest (MessageDigest/getInstance "SHA-256")
        buf (byte-array 65536)]
    (with-open [in (io/input-stream file)]
      (loop []
        (let [n (.read in buf)]
          (when (pos? n)
            (.update digest buf 0 n)
            (recur)))))
    (apply str (map #(format "%02x" (bit-and % 0xff)) (.digest digest)))))

(defn valid-sha256?
  [s]
  (boolean (and (string? s) (re-matches #"[0-9a-fA-F]{64}" s))))

(defn pinned-sha256
  "The checksum to hold the binary to: :sha256 from the project when it
  gives one (for a release this plugin does not pin), else the pinned one.
  An error when there is neither, or :sha256 is not a checksum."
  [checksums version target sha256-override]
  (cond
    (some? sha256-override)
    (if (valid-sha256? sha256-override)
      (str/lower-case sha256-override)
      (fail (str "lein-greenshift: :sha256 " (pr-str sha256-override)
                 " is not a SHA-256 checksum (64 hex digits).")))

    :else
    (or (get-in checksums [version target])
        (fail (str "lein-greenshift: no pinned checksum for greenshift " version
                   " on " target "; this plugin pins "
                   (str/join ", " (sort (keys checksums)))
                   ". Use one of those, upgrade lein-greenshift, or give :sha256"
                   " (from the release's .sha256 file, checked independently).")))))

(defn verify!
  "Returns file when its SHA-256 is expected, else an error."
  [file expected what]
  (let [actual (sha256-hex file)]
    (if (= actual (str/lower-case expected))
      file
      (fail (str "lein-greenshift: checksum mismatch for " what
                 ": expected " expected ", got " actual
                 ". Not running it.")
            :expected expected :actual actual))))

;;; Download and cache

(defn asset-name [version target]
  (str "greenshift-v" version "-" target))

(defn asset-url [base version target]
  (str base "/v" version "/" (asset-name version target)))

(defn default-cache-root
  "~/.lein/greenshift, or under $LEIN_HOME."
  []
  (io/file (or (System/getenv "LEIN_HOME")
               (str (System/getProperty "user.home") "/.lein"))
           "greenshift"))

(defn cached-binary
  [cache-root version target]
  (io/file cache-root version target "greenshift"))

(defn- fetch!
  "Copies url to file. HTTP redirects are followed, but never from https
  to anything else (HttpURLConnection does not cross protocols)."
  [url ^File file]
  (let [conn (.openConnection (URL. url))]
    (when (instance? HttpURLConnection conn)
      (.setConnectTimeout ^HttpURLConnection conn 30000)
      (.setReadTimeout ^HttpURLConnection conn 60000)
      (let [code (.getResponseCode ^HttpURLConnection conn)]
        (when-not (= 200 code)
          (throw (IOException. (str "HTTP " code))))))
    (with-open [in (.getInputStream conn)]
      (io/copy in file))))

(defn- move-into-place! [^File from ^File to]
  (let [replace StandardCopyOption/REPLACE_EXISTING]
    (try
      (Files/move (.toPath from) (.toPath to)
                  (into-array CopyOption [StandardCopyOption/ATOMIC_MOVE replace]))
      (catch AtomicMoveNotSupportedException _
        (Files/move (.toPath from) (.toPath to) (into-array CopyOption [replace]))))))

(defn install!
  "The verified binary for version and target, downloading it into
  cache-root first unless a copy there matches sha256. A cached copy is
  checked on every use, and one that does not match is downloaded again.
  The download goes to a temporary file beside its place and is moved
  into place only once it matches, so no unverified binary is ever left
  where it would be run."
  [{:keys [cache-root base version target sha256]}]
  (let [bin (cached-binary cache-root version target)
        url (asset-url base version target)]
    (if (and (.isFile bin) (= sha256 (sha256-hex bin)))
      bin
      (let [dir (doto (.getParentFile bin) (.mkdirs))
            tmp (File/createTempFile "greenshift-" ".download" dir)]
        (try
          (try
            (fetch! url tmp)
            (catch IOException e
              (fail (str "lein-greenshift: could not download greenshift " version
                         " from " url ": " (or (.getMessage e) (str e)))
                    :url url)))
          (verify! tmp sha256 (str url " (pinned for greenshift " version ")"))
          (.setExecutable tmp true false)
          (move-into-place! tmp bin)
          bin
          (finally
            (.delete tmp)))))))

;;; Configuration and running

(defn resolve-binary
  "The greenshift binary to run, as a File, for the project's :greenshift
  map: its :path as given (resolved against root, not checksummed: it is
  the user's own build), else the release :version (default: the pinned
  default), installed and verified against its pinned checksum, or the
  project's :sha256."
  [{:keys [path version sha256] :as _config}
   {:keys [root cache-root base checksums target]
    :or {base release-base checksums pins/checksums}}]
  (if (some? path)
    (let [f (io/file (str path))
          f (if (.isAbsolute f) f (io/file root (str path)))]
      (cond
        (not (.isFile f))
        (fail (str "lein-greenshift: :greenshift :path " (pr-str (str path))
                   " is not a file (resolved to " f ")."))
        (not (.canExecute f))
        (fail (str "lein-greenshift: :greenshift :path " f " is not executable."))
        :else f))
    (let [version (normalize-version (or version pins/default-version))
          target (or target (current-target))
          sha256 (pinned-sha256 checksums version target sha256)]
      (install! {:cache-root (or cache-root (default-cache-root))
                 :base base
                 :version version
                 :target target
                 :sha256 sha256}))))

(defn run-binary
  "Runs bin with args in dir, the standard streams inherited, and returns
  its exit code."
  [^File bin args dir]
  (let [pb (doto (ProcessBuilder. ^java.util.List (into [(.getPath bin)] (map str args)))
             (.directory (io/file dir))
             (.inheritIO))]
    (.waitFor (.start pb))))
