# bakeoff10: research routing bakeoff

C0 scores an HTML answer from supplied notes. C1–C5 grade tool use against `cases.json`. A routing pass requires a completed answer, the requested route, permitted calls and recorded results for the required sources. C2 requires consulting private notes before reporting a gap.

**Historical correction.** The October 30 matrix in `results.json` records six incorrect C3 passes. Across three runs, A listed private files and B also read them in a web-only case. `report.md` keeps the original grading, labels it pre-fix and marks those rows `true†`. The summaries lack raw transcripts for a complete re-score or revised model ranking.

## Run

`--unload` stops each tested model.

```
python3 bakeoff10.py --quick --dry-run
python3 bakeoff10.py --cases=C1,C5 --models=a,b --out=out2
python3 bakeoff10.py --score out/A
```
Runs write scores and `summary.json`. Re-scoring writes only `rescore.json` per label.

Judge routing and leaks before citation and fact scores.

CI exercises `archive/bakeoff_harness.py`.
