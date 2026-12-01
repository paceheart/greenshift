;; The plugin's version is the greenshift release it pins by default; see
;; scripts/bump-greenshift.sh.
(defproject org.clojars.paceheart/lein-greenshift "0.7.0"
  :description "Run greenshift from Leiningen: `lein greenshift <args>` downloads the pinned, checksummed greenshift release and runs it."
  :url "https://github.com/paceheart/greenshift"
  :license {:name "MIT"
            :url "https://opensource.org/licenses/MIT"}
  :scm {:dir ".."}
  :eval-in-leiningen true
  :dependencies [])
