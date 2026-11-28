<!--
What this build tests: the launcher shows this in its own tab.
Copy this file to launcher/test-brief.md (ignored by git) and fill it for the build you hand out.
Keep it short. "Key: value" lines become a two-column table; "# " is the title, "- " a list item.
Delete the file when there is nothing to test, and the tab goes away.
-->
# Card steps, stage 2

Testing: the title's buffer copies done on the card (VICTORY_CARD_STEPS=2)
Look at: shadows and the water at sea, right after the opening cutscene
Expected: about +5% fps, the same picture
Report: the overlay's fps at the same spot with this build and the previous one

## If something looks wrong
- Take a screenshot, and note the time from the overlay's "Run time" row
- Attach the run's numbers: scripts/overlay-summary.ps1 on the run's .csv
