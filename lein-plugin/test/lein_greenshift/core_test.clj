(ns lein-greenshift.core-test
  "No test touches the network: releases are served from a local
  directory through file: URLs, or over HTTP on 127.0.0.1, and the
  binary is a shell script."
  (:require [clojure.java.io :as io]
            [clojure.string :as str]
            [clojure.test :refer [deftest is testing use-fixtures]]
            [lein-greenshift.core :as core]
            [lein-greenshift.pins :as pins]
            [leiningen.core.main :as main]
            [leiningen.greenshift :as task])
  (:import (java.io File)
           (java.nio.file Files)
           (java.nio.file.attribute FileAttribute)))

(def ^:dynamic *dir* nil)

(use-fixtures :each
  (fn [t]
    (let [dir (.toFile (Files/createTempDirectory "lein-greenshift-test"
                                                  (make-array FileAttribute 0)))]
      (try
        (binding [*dir* dir] (t))
        (finally
          (doseq [f (reverse (file-seq dir))] (.delete ^File f)))))))

(def target "x86_64-unknown-linux-musl")

;; Prints its working directory and arguments, one a line, then exits
;; with the status in $FAKE_EXIT (default 0), or 7 for an argument "boom".
(def fake-script
  (str "#!/bin/sh\n"
       "pwd\n"
       "for a in \"$@\"; do printf '%s\\n' \"$a\"; [ \"$a\" = boom ] && exit 7; done\n"
       "exit 0\n"))

(defn- error-message
  "The message of the lein-greenshift error f throws, or nil."
  [f]
  (try (f) nil
       (catch clojure.lang.ExceptionInfo e
         (when (:lein-greenshift/error (ex-data e)) (.getMessage e)))))

(defn- release-dir
  "A local release directory laid out as GitHub's: <base>/v<version>/<asset>.
  Returns {:base url :sha256 hex :asset file}."
  ([version] (release-dir version fake-script))
  ([version content]
   (let [base (io/file *dir* "releases")
         asset (io/file base (str "v" version) (core/asset-name version target))]
     (io/make-parents asset)
     (spit asset content)
     {:base (str (.toURI base)) :sha256 (core/sha256-hex asset) :asset asset})))

(defn- opts [base checksums]
  {:root (str *dir*) :cache-root (io/file *dir* "cache")
   :base (str/replace base #"/$" "") :checksums checksums :target target})

;;; Platform

(deftest platform-resolution
  (is (= target (core/target "Linux" "amd64")))
  (is (= target (core/target "Linux" "x86_64")))
  (is (nil? (core/target "Linux" "aarch64")))
  (is (nil? (core/target "Mac OS X" "aarch64")))
  (is (nil? (core/target "Mac OS X" "x86_64")))
  (is (nil? (core/target "Windows 11" "amd64")))
  (testing "the pinned release covers every target we resolve"
    (is (contains? (get pins/checksums pins/default-version) target))))

(deftest asset-names-follow-release-yml
  (is (= "https://github.com/paceheart/greenshift/releases/download/v0.7.0/greenshift-v0.7.0-x86_64-unknown-linux-musl"
         (core/asset-url core/release-base "0.7.0" target))))

(deftest versions
  (is (= "0.7.0" (core/normalize-version "0.7.0")))
  (is (= "0.7.0" (core/normalize-version "v0.7.0")))
  (doseq [bad ["0.7" "../0.7.0" "0.07.0" "0.7.0-rc.1" "" nil]]
    (is (error-message #(core/normalize-version bad)) (pr-str bad))))

(deftest pins-are-checksums
  (is (= pins/default-version (re-find #"[0-9.]+" pins/default-version)))
  (doseq [[version targets] pins/checksums
          [t sha] targets]
    (is (core/valid-sha256? sha) (str version " " t))
    (is (= sha (str/lower-case sha)))))

;;; Checksums

(deftest checksum-verification
  (let [f (io/file *dir* "f")]
    (spit f "hello\n")
    (let [good "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"]
      (testing "a matching file passes"
        (is (= good (core/sha256-hex f)))
        (is (= f (core/verify! f good "f")))
        (is (= f (core/verify! f (str/upper-case good) "f"))))
      (testing "a mismatch fails, naming both checksums"
        (let [msg (error-message #(core/verify! f (apply str (repeat 64 "0")) "f"))]
          (is (re-find #"checksum mismatch" msg))
          (is (str/includes? msg good)))))))

(deftest pinned-sha256-selection
  (let [sha (apply str (repeat 64 "a"))
        checksums {"1.2.3" {target sha}}]
    (is (= sha (core/pinned-sha256 checksums "1.2.3" target nil)))
    (is (= sha (core/pinned-sha256 {} "9.9.9" target (str/upper-case sha))))
    (is (re-find #"no pinned checksum.*1\.2\.3"
                 (error-message #(core/pinned-sha256 checksums "9.9.9" target nil))))
    (is (re-find #"not a SHA-256"
                 (error-message #(core/pinned-sha256 checksums "1.2.3" target "abc"))))))

;;; Install and cache

(deftest install-downloads-verifies-and-caches
  (let [{:keys [base sha256 asset]} (release-dir "1.2.3")
        o (opts base {"1.2.3" {target sha256}})
        bin (core/resolve-binary {:version "1.2.3"} o)]
    (testing "installed under <cache>/<version>/<target>, executable"
      (is (= (io/file *dir* "cache" "1.2.3" target "greenshift") bin))
      (is (.canExecute bin))
      (is (= sha256 (core/sha256-hex bin))))
    (testing "no temporary download is left behind"
      (is (= ["greenshift"] (vec (.list (.getParentFile bin))))))
    (testing "a second run reuses the cache, without downloading"
      (.delete asset)
      (let [mtime (.lastModified bin)]
        (is (= bin (core/resolve-binary {:version "1.2.3"} o)))
        (is (= mtime (.lastModified bin)))))))

(deftest tampered-cache-is-replaced
  (let [{:keys [base sha256]} (release-dir "1.2.3")
        o (opts base {"1.2.3" {target sha256}})
        bin (core/resolve-binary {:version "1.2.3"} o)]
    (spit bin "#!/bin/sh\necho tampered\n")
    (is (= sha256 (core/sha256-hex (core/resolve-binary {:version "1.2.3"} o))))))

(deftest tampered-release-fails-closed
  (let [{:keys [base]} (release-dir "1.2.3")
        o (opts base {"1.2.3" {target (apply str (repeat 64 "0"))}})
        msg (error-message #(core/resolve-binary {:version "1.2.3"} o))]
    (is (re-find #"checksum mismatch" msg))
    (testing "nothing is installed, and no download is left behind"
      (let [dir (io/file *dir* "cache" "1.2.3" target)]
        (is (empty? (.list dir)))))))

(deftest download-failure
  (let [o (opts (str (.toURI (io/file *dir* "nowhere"))) {"1.2.3" {target (apply str (repeat 64 "0"))}})
        msg (error-message #(core/resolve-binary {:version "1.2.3"} o))]
    (is (re-find #"could not download greenshift 1\.2\.3" msg))
    (is (empty? (.list (io/file *dir* "cache" "1.2.3" target))))))

(defn- serve
  "Serves dir over HTTP on localhost while running f with the server's base
  URL. /redirect/<path> answers 302 to /<path>; a missing file is a 404."
  [^File dir f]
  (let [server (com.sun.net.httpserver.HttpServer/create
                (java.net.InetSocketAddress. "127.0.0.1" 0) 0)]
    (.createContext server "/"
                    (reify com.sun.net.httpserver.HttpHandler
                      (handle [_ ex]
                        (let [path (.getPath (.getRequestURI ex))
                              file (io/file dir (subs path 1))]
                          (cond
                            (str/starts-with? path "/redirect/")
                            (do (.add (.getResponseHeaders ex) "Location"
                                      (subs path (count "/redirect")))
                                (.sendResponseHeaders ex 302 -1))
                            (.isFile file)
                            (do (.sendResponseHeaders ex 200 (.length file))
                                (with-open [out (.getResponseBody ex)]
                                  (io/copy file out)))
                            :else (.sendResponseHeaders ex 404 -1))
                          (.close ex)))))
    (.start server)
    (try
      (f (str "http://127.0.0.1:" (.getPort (.getAddress server))))
      (finally (.stop server 0)))))

(deftest http-download
  (let [{:keys [sha256]} (release-dir "1.2.3")
        releases (io/file *dir* "releases")]
    (serve releases
           (fn [base]
             (testing "200, after a redirect: installed"
               (let [o (opts (str base "/redirect") {"1.2.3" {target sha256}})]
                 (is (= sha256 (core/sha256-hex (core/resolve-binary {:version "1.2.3"} o))))))
             (testing "404: a download error, nothing installed"
               (let [o (opts base {"1.2.5" {target sha256}})]
                 (is (re-find #"could not download greenshift 1\.2\.5 .*HTTP 404"
                              (error-message #(core/resolve-binary {:version "1.2.5"} o))))
                 (is (empty? (.list (io/file *dir* "cache" "1.2.5" target))))))))))

(deftest unpinned-version-and-sha256-override
  (let [{:keys [base sha256]} (release-dir "1.2.4")
        o (opts base {"1.2.3" {target (apply str (repeat 64 "0"))}})]
    (is (re-find #"no pinned checksum for greenshift 1\.2\.4"
                 (error-message #(core/resolve-binary {:version "1.2.4"} o))))
    (is (.isFile (core/resolve-binary {:version "v1.2.4" :sha256 sha256} o)))))

(deftest unsupported-platform
  (with-redefs [core/target (constantly nil)]
    (is (re-find #"no greenshift release binary for"
                 (error-message #(core/resolve-binary {} {:root (str *dir*)}))))))

;;; :path override

(deftest path-override
  (let [bin (io/file *dir* "bin" "greenshift")]
    (io/make-parents bin)
    (spit bin fake-script)
    (testing "not executable"
      (is (re-find #"not executable" (error-message #(core/resolve-binary {:path (str bin)} {:root "/"})))))
    (.setExecutable bin true)
    (testing "absolute, used as is, even with no checksum and no platform"
      (with-redefs [core/target (constantly nil)]
        (is (= bin (core/resolve-binary {:path (str bin) :version "9.9.9"} {:root "/"})))))
    (testing "relative to the project root"
      (is (= (io/file *dir* "bin/greenshift")
             (core/resolve-binary {:path "bin/greenshift"} {:root (str *dir*)}))))
    (testing "missing"
      (is (re-find #"is not a file" (error-message #(core/resolve-binary {:path "nope"} {:root (str *dir*)})))))))

;;; Running

(defn- run-task
  "Runs the lein task in a project rooted at *dir* whose :greenshift :path
  is the fake binary; returns {:exit code :out stdout :err stderr}.
  stdout is the child's, captured with a redirect through a script."
  [args]
  (let [out (io/file *dir* "out.txt")
        fake (io/file *dir* "fake-greenshift")
        wrapper (io/file *dir* "greenshift-wrapper")]
    (spit fake fake-script)
    (.setExecutable fake true)
    ;; inheritIO hands the child the JVM's real stdout, not *out*; the
    ;; wrapper sends it to a file instead.
    (spit wrapper (str "#!/bin/sh\nexec " (.getPath fake) " \"$@\" > " (.getPath out) "\n"))
    (.setExecutable wrapper true)
    (let [project {:root (str *dir*) :greenshift {:path (str wrapper)}}
          err (java.io.StringWriter.)
          exit (binding [main/*exit-process?* false
                         *err* err]
                 (try (apply task/greenshift project args) 0
                      (catch clojure.lang.ExceptionInfo e
                        (or (:exit-code (ex-data e)) (throw e)))))]
      {:exit exit :out (when (.exists out) (slurp out)) :err (str err)})))

(deftest args-cwd-and-exit-code-pass-through
  (testing "arguments arrive as given, in the project root"
    (let [{:keys [exit out]} (run-task ["--version" "a b" "--" "*"])]
      (is (= 0 exit))
      (is (= [(.getCanonicalPath *dir*) "--version" "a b" "--" "*"]
             (str/split-lines out)))))
  (testing "a non-zero exit is lein's"
    (is (= 7 (:exit (run-task ["x" "boom"]))))))

(deftest task-errors-exit-non-zero
  (let [project {:root (str *dir*) :greenshift {:path "missing"}}
        err (java.io.StringWriter.)
        e (binding [main/*exit-process?* false *err* err]
            (try (task/greenshift project) nil
                 (catch clojure.lang.ExceptionInfo e e)))]
    (is (= 1 (:exit-code (ex-data e))))
    (is (re-find #"lein-greenshift: .*is not a file" (str err)))))

(deftest task-io-errors-exit-with-a-message
  (testing "a cache that cannot be written: a message, not a stack trace"
    (let [blocker (io/file *dir* "not-a-dir")
          err (java.io.StringWriter.)]
      (spit blocker "")
      (let [e (with-redefs [core/default-cache-root (constantly (io/file blocker "greenshift"))
                            core/current-target (constantly target)]
                (binding [main/*exit-process?* false *err* err]
                  (try (task/greenshift {:root (str *dir*)}) nil
                       (catch clojure.lang.ExceptionInfo e e))))]
        (is (= 1 (:exit-code (ex-data e))))
        (is (re-find #"^lein-greenshift: " (str err)))))))
