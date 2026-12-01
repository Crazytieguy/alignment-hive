declare module 'claude-code' {
  interface PluginState {
    'tldr': {
      /** Collapsing on (mirrors $.store 'enabled', which persists across sessions). */
      isOn: boolean
      /** By message id: the TL;DR, '' while none; a summary (not a failure) is kept with the transcript. */
      line: StateFamily<string>
      /** By message id: the person pressed [ more ]. */
      isExpanded: StateFamily<boolean>
      /** The person has used [ more ], [ less ] or /tldr (mirrors $.store 'learned'). */
      isLearned: boolean
      /** A main-loop turn is running, so a block it draws may still grow. */
      isTurnRunning: boolean
    }
  }
}
