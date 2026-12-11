# update-1: stopped

The first try at bench/update.sh, stopped during its first run. The
stream planner (iets eval-jobs piped into `triskaidekaphile stream`) had
planned 3,415 jobs, building harfbuzz, gettext and the like that the caches
have; Nix's dry run of the same update was 189 builds. Callisto was
restored to its snapshot by hand. The causes were found and fixed (bdef1c8:
no inferring "new" from a missed input; later f1166ad: nothing planned
before a root wants it, misses not trusted). update-2 onward used the batch
planner until update-6.
