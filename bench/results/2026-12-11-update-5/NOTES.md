# update-5: prefetch everything?

As update-4 (five hosts' systems from nixconf's `update` branch, eval to
everything built, luna with Callisto), with triskaidekaphile prefetching
every substitute instead of the ones `plan::worth_prefetching` picks.

| | r1 | r2 | r3 | mean |
|---|---|---|---|---|
| nix | 326.3 | 412.5 | 429.0 | 389.3 |
| tk | 270.9 | 286.9 | 278.5 | 278.8 |
| tk, all 708 prefetched | 432.2 | 440.9 | 564.9 | 479.3 |

triskaidekaphile won all three rounds, 28% on the mean, and was steady
(271-287 s). Prefetching everything was the slowest: every NAR is written
twice (the cache directory, then the store), and with all of them that
cost more than downloading out of order saved. The model's selection
(240-285 of about 710 here) is right; prefetching none is wrong as well
(update-4: 431 s). The experiment switch is gone again.

The variants share the set's history, and the prefetch-all runs pulled
the learned rates down (1.7-3.8 MB/s down) for the plain runs after them;
triskaidekaphile did well anyway.

Over update-3, -4 and -5 (ten rounds each): triskaidekaphile 348.7 s,
Nix 373.0 s on the mean. update-3 went to Nix (13%), update-4 (13%) and
update-5 (28%) to triskaidekaphile.
