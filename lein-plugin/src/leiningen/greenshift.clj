(ns leiningen.greenshift
  "Run greenshift."
  (:require [leiningen.core.main :as main]
            [lein-greenshift.core :as core]))

(defn ^:no-project-needed ^:pass-through-help greenshift
  "Run greenshift with the given arguments, in the project's root.

  The first run downloads the pinned greenshift release for this platform
  into ~/.lein/greenshift/<version>/ and checks it against the SHA-256
  pinned in the plugin; a binary that does not match is never run.

  project.clj may set
    :greenshift {:version \"X.Y.Z\"   ; a release this plugin pins
                 :sha256 \"...\"      ; with :version, for one it does not
                 :path \"/local/greenshift\"} ; run this binary instead

  greenshift's exit code is lein's."
  [project & args]
  (let [root (or (:root project) (System/getProperty "user.dir"))
        bin (try
              (core/resolve-binary (:greenshift project) {:root root})
              (catch clojure.lang.ExceptionInfo e
                (if (:lein-greenshift/error (ex-data e))
                  (main/abort (.getMessage e))
                  (throw e))))
        code (core/run-binary bin args root)]
    (when-not (zero? code)
      (main/exit code))))
