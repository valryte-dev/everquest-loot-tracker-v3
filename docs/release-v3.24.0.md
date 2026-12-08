# EverQuest Loot Tracker v3.24.0

- **Quest rewards:** Hover over quest text in Live Loot or Linked Loot to see the reward. Click a multi-quest label to pin its reward list and inspect each item without closing the panel.
- **Linked loot:** Recover more guild and group loot lists when the game log drops link markers. Use **Linked Loot → Rescan active log** to revisit missed messages in the active log.
- **Experience:** Ignore assumed level-reset readings when estimating XP yield and pace, and calculate rates from the same time intervals as the measured XP.
- **Splits:** Filter potential income by player. Brief and detailed copied summaries follow the selection.
- **Discord timers:** Opt in to sharing timer updates as readable Discord posts. Optional Discord pairing uses the paired account's handle and avatar on webhook posts; a manual handle is also available. Geb's recurring countdown stays local to the tracker.

The tracker applies additive database migrations through schema 57 on upgrade. Discord timer sharing is optional and requires a configured channel webhook. The separately hosted Discord bot is not included in the desktop installers.
