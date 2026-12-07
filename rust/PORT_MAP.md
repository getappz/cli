# Port map: t3code

Three units have verified Rust ports. The remaining-unit list comes from the last full Rust Anything scan.

## Ports

| Unit                                       | Crate                      | In Rust                                     | Kept in the original | Cases | Last diff | Original  |
| ------------------------------------------ | -------------------------- | ------------------------------------------- | -------------------- | ----: | --------: | --------- |
| `packages/shared/src/gitPatchPath.ts`      | `rust/gitpatchpath-rs`     | `quoteGitPatchPath`, `unquoteGitPatchPath`  | -                    |   460 |   460/460 | unchanged |
| `apps/server/src/imageMime.ts`             | `rust/imagemime-rs`        | `parseBase64DataUrl`, `inferImageExtension` | -                    |   461 |   461/461 | unchanged |
| `apps/server/src/assets/assetByteRange.ts` | `rust/asset-byte-range-rs` | `assetByteRange`                            | -                    |   249 |   249/249 | unchanged |

## Not ported yet

In the order `analyze` suggests.

| Unit                                                                            | Status  | Lines | Exports | Readiness |
| ------------------------------------------------------------------------------- | ------- | ----: | ------: | --------: |
| `packages/shared/src/String.ts`                                                 | ready   |    93 |       2 |        89 |
| `packages/client-runtime/src/providerInstanceIds.ts`                            | ready   |    25 |       2 |       100 |
| `packages/shared/src/triagePrompt.ts`                                           | ready   |    22 |       2 |        98 |
| `packages/shared/src/databaseMigrationLog.ts`                                   | ready   |    37 |       2 |        95 |
| `packages/shared/src/markdownWindowsPaths.ts`                                   | ready   |    56 |       2 |        88 |
| `packages/shared/src/proposedPlanText.ts`                                       | ready   |    91 |       3 |        80 |
| `packages/shared/src/markdownTaskEdits.ts`                                      | ready   |    21 |       2 |        93 |
| `packages/shared/src/composerTrigger.ts`                                        | ready   |   152 |      10 |        79 |
| `packages/client-runtime/src/highlightingExtensions.ts`                         | ready   |    16 |       0 |       100 |
| `packages/shared/src/diffCutLines.ts`                                           | ready   |    13 |       3 |        99 |
| `apps/web/src/composer-rich-text.ts`                                            | ready   |   180 |       2 |        74 |
| `packages/shared/src/threadSearch.ts`                                           | ready   |    34 |       2 |       100 |
| `infra/task-cache/src/developerAuth.ts`                                         | ready   |    32 |       0 |        85 |
| `packages/shared/src/cliArgs.ts`                                                | ready   |    98 |       2 |        94 |
| `apps/web/src/themeCss.ts`                                                      | ready   |    91 |       1 |        98 |
| `packages/client-runtime/src/reviewGuideTour.ts`                                | ready   |   186 |       8 |        87 |
| `packages/shared/src/markdownListIndentation.ts`                                | ready   |   182 |       1 |        82 |
| `packages/shared/src/mcpResponsePayloads.ts`                                    | ready   |    89 |       2 |        75 |
| `packages/shared/src/terminalLabels.ts`                                         | ready   |    23 |       3 |       100 |
| `packages/contracts/src/orchestrationV2IdTable.ts`                              | caution |   104 |       1 |        94 |
| `packages/shared/src/FeatureFlags.ts`                                           | ready   |    45 |       2 |        91 |
| `packages/shared/src/generatedImageMarkdown.ts`                                 | ready   |    57 |       1 |        81 |
| `packages/shared/src/grepOutput.ts`                                             | ready   |    99 |       1 |        93 |
| `apps/web/src/composer-code-block.ts`                                           | ready   |   179 |       6 |        78 |
| `packages/client-runtime/src/composerModelMentions.ts`                          | ready   |    86 |       3 |        84 |
| `packages/client-runtime/src/diffFileOrder.ts`                                  | ready   |   315 |       2 |        71 |
| `packages/client-runtime/src/pullRequestSelection.ts`                           | caution |    42 |       5 |        98 |
| `packages/shared/src/composerInlineTokens.ts`                                   | ready   |   190 |       4 |        70 |
| `packages/shared/src/desktopAppControl.ts`                                      | caution |    37 |       1 |        95 |
| `packages/shared/src/pinOrderKey.ts`                                            | ready   |    74 |       3 |        83 |
| `packages/shared/src/video.ts`                                                  | ready   |    23 |       1 |        96 |
| `apps/server/src/claude-history-worker.ts`                                      | ready   |     3 |       0 |        98 |
| `packages/client-runtime/src/textPaste.ts`                                      | ready   |    69 |       5 |       100 |
| `scripts/linux-glibc.ts`                                                        | ready   |    83 |       2 |        91 |
| `apps/web/src/composer-list-continuation.ts`                                    | ready   |   337 |       4 |        77 |
| `apps/web/src/proposedPlan.ts`                                                  | ready   |    83 |       4 |        98 |
| `packages/client-runtime/src/mediaReference.ts`                                 | ready   |    80 |       3 |        93 |
| `packages/client-runtime/src/mediaSource.ts`                                    | ready   |   100 |       1 |        99 |
| `packages/shared/src/cloneUrl.ts`                                               | ready   |   104 |       6 |        81 |
| `packages/shared/src/pullRequestComposerTrigger.ts`                             | ready   |   142 |       8 |        88 |
| `packages/shared/src/sourceControl.ts`                                          | ready   |    14 |       2 |       100 |
| `apps/web/src/terminal-links.ts`                                                | ready   |   268 |       5 |        59 |
| `packages/client-runtime/src/promptLinks.ts`                                    | ready   |   114 |       4 |       100 |
| `packages/client-runtime/src/scheduledTaskWorktree.ts`                          | ready   |    15 |       1 |       100 |
| `packages/contracts/src/threadMetadataMcp.ts`                                   | ready   |    63 |       1 |        95 |
| `packages/shared/src/inlineSkills.ts`                                           | ready   |    28 |       2 |        94 |
| `packages/shared/src/orchestrationV2BoundedSnapshot.ts`                         | ready   |    42 |       3 |       100 |
| `packages/shared/src/projectFavicon.ts`                                         | ready   |    35 |       4 |        91 |
| `packages/shared/src/schemaJson.ts`                                             | ready   |    92 |       4 |        92 |
| `packages/shared/src/searchRanking.ts`                                          | ready   |   172 |       4 |        91 |
| `scripts/i18n-untranslated.ts`                                                  | ready   |    33 |       0 |        87 |
| `infra/relay/src/previewStages.ts`                                              | ready   |    59 |       5 |        94 |
| `packages/client-runtime/src/filePreview.ts`                                    | ready   |    44 |       1 |        99 |
| `packages/client-runtime/src/modelSearch.ts`                                    | ready   |   113 |       2 |       100 |
| `packages/shared/src/assistantCitations.ts`                                     | ready   |   264 |      12 |        68 |
| `packages/shared/src/codexFileCitations.ts`                                     | ready   |    76 |       2 |        93 |
| `packages/shared/src/delimitedPreview.ts`                                       | ready   |   172 |       3 |        88 |
| `packages/shared/src/markdownGithubAlerts.ts`                                   | ready   |    47 |       1 |        99 |
| `packages/shared/src/testing/`                                                  | ready   |    66 |       1 |       100 |
| `scripts/linux-after-pack.ts`                                                   | ready   |    38 |       1 |        98 |
| `apps/desktop/src/legacyLocalStorageMerge.ts`                                   | caution |    89 |       1 |        92 |
| `infra/task-cache/src/telemetryAuth.ts`                                         | ready   |    38 |       2 |        95 |
| `packages/client-runtime/src/issuePresentation.ts`                              | ready   |    67 |       2 |        98 |
| `packages/issue-tracker-linear/src/shared/`                                     | ready   |    10 |       1 |        98 |
| `packages/shared/src/cliRelease.ts`                                             | ready   |   127 |      15 |        91 |
| `packages/shared/src/imageDimensions.ts`                                        | ready   |   126 |       1 |       100 |
| `apps/web/src/diffFileActions.ts`                                               | ready   |   103 |       3 |        96 |
| `apps/web/src/providerSkillSearch.ts`                                           | ready   |    98 |       2 |       100 |
| `apps/web/src/wslPaths.ts`                                                      | ready   |   137 |       4 |        98 |
| `packages/client-runtime/src/handoff.ts`                                        | ready   |   118 |       3 |       100 |
| `packages/shared/src/composerPullRequestMatches.ts`                             | ready   |   104 |       3 |        93 |
| `packages/shared/src/fileLinks.ts`                                              | ready   |   176 |       7 |        78 |
| `packages/shared/src/markdownLeadingWhitespace.ts`                              | ready   |   311 |       4 |        78 |
| `packages/shared/src/notebookOutput.ts`                                         | caution |    54 |       2 |        96 |
| `packages/shared/src/orchestrationV2Timeline.ts`                                | ready   |   124 |       3 |        93 |
| `packages/shared/src/semver.ts`                                                 | ready   |   209 |       4 |        97 |
| `packages/shared/src/usageLimitsCopy.ts`                                        | ready   |   216 |       7 |        96 |
| `packages/source-control-tanstack-source/src/shared/`                           | ready   |   173 |       2 |        89 |
| `apps/desktop/src/linuxSecretStorage.ts`                                        | ready   |    56 |       2 |       100 |
| `apps/web/src/composer-code-languages.ts`                                       | ready   |   101 |       5 |        94 |
| `apps/web/src/portDiscoveryState.ts`                                            | ready   |    73 |       3 |        99 |
| `apps/web/src/projectScripts.ts`                                                | ready   |   113 |       7 |        84 |
| `apps/web/src/reopenClosedView.ts`                                              | caution |   164 |       4 |        99 |
| `apps/web/src/shortcutModifierState.ts`                                         | keep    |   129 |       0 |        95 |
| `packages/client-runtime/src/sourceControlClients.ts`                           | ready   |    57 |       3 |        87 |
| `packages/shared/src/devHome.ts`                                                | ready   |    55 |       0 |        94 |
| `packages/shared/src/themeCss.ts`                                               | ready   |   137 |       3 |        72 |
| `apps/server/src/httpResponseErrorGuard.ts`                                     | ready   |    80 |       3 |       100 |
| `apps/web/src/composer-logic.ts`                                                | ready   |   306 |      11 |        87 |
| `apps/web/src/filePathDisplay.ts`                                               | ready   |    48 |       1 |       100 |
| `apps/web/src/modelPickerVisibility.ts`                                         | ready   |    23 |       3 |        97 |
| `apps/web/src/projectIdentity.ts`                                               | ready   |    24 |       1 |        96 |
| `apps/web/src/test-fixtures.ts`                                                 | ready   |   261 |       5 |        99 |
| `packages/client-runtime/src/changeRequestLinks.ts`                             | ready   |   167 |       6 |       100 |
| `packages/client-runtime/src/composerThreadItems.ts`                            | ready   |   147 |       3 |        94 |
| `packages/client-runtime/src/contractLabels.ts`                                 | ready   |   219 |      14 |        99 |
| `packages/client-runtime/src/hostPressureDismissals.ts`                         | ready   |    86 |       3 |       100 |
| `packages/client-runtime/src/issueLinks.ts`                                     | ready   |   164 |       3 |        99 |
| `packages/client-runtime/src/issueSelection.ts`                                 | ready   |   106 |       8 |       100 |
| `packages/client-runtime/src/load-balancing.ts`                                 | ready   |    37 |       1 |       100 |
| `packages/client-runtime/src/locales.ts`                                        | ready   |    50 |       3 |       100 |
| `packages/client-runtime/src/providerUpdateRequiredModels.ts`                   | ready   |   104 |       2 |       100 |
| `packages/client-runtime/src/pullRequestEditing.ts`                             | ready   |    98 |       8 |       100 |
| `packages/client-runtime/src/pullRequestReviewers.ts`                           | ready   |    86 |       3 |       100 |
| `packages/client-runtime/src/threadRowLayout.ts`                                | ready   |   267 |      11 |        91 |
| `packages/client-runtime/src/turnFoldReplies.ts`                                | ready   |   125 |       2 |        93 |
| `packages/client-runtime/src/userMessage.ts`                                    | ready   |   128 |       3 |        90 |
| `packages/contracts/src/index.ts`                                               | ready   |    81 |       0 |       100 |
| `packages/contracts/src/projectClone.ts`                                        | ready   |    98 |       2 |       100 |
| `packages/contracts/src/review.ts`                                              | ready   |   105 |       0 |       100 |
| `packages/contracts/src/worktreeMcp.ts`                                         | caution |    95 |       1 |       100 |
| `packages/provider-core/src/modelShortName.ts`                                  | ready   |    62 |       1 |        98 |
| `packages/secret-provider-core/src/shared/`                                     | caution |    29 |       2 |       100 |
| `packages/shared/src/agentAwareness.ts`                                         | ready   |   185 |       3 |       100 |
| `packages/shared/src/authScopeOptions.ts`                                       | ready   |   131 |       1 |       100 |
| `packages/shared/src/codexAuthHandoff.ts`                                       | ready   |   120 |       6 |        97 |
| `packages/shared/src/desktopBootstrapToken.ts`                                  | ready   |    28 |       0 |        99 |
| `packages/shared/src/favicon.ts`                                                | ready   |    78 |       2 |       100 |
| `packages/shared/src/keybindingMatching.ts`                                     | ready   |   141 |       6 |       100 |
| `packages/shared/src/markdownMath.ts`                                           | ready   |    79 |       3 |        80 |
| `packages/shared/src/markdownOrderedListNumbers.ts`                             | ready   |    45 |       4 |        89 |
| `packages/shared/src/orchestrationV2ManualContinuation.ts`                      | ready   |    39 |       1 |       100 |
| `packages/shared/src/projectSettings.ts`                                        | ready   |   285 |       8 |        90 |
| `packages/shared/src/providerAuthReturnUrl.ts`                                  | ready   |    32 |       1 |       100 |
| `packages/shared/src/relayAuth.ts`                                              | ready   |    80 |       5 |        95 |
| `packages/shared/src/socketFrameParts.ts`                                       | ready   |    64 |       3 |        89 |
| `packages/shared/src/thirdPartyLicenses.ts`                                     | ready   |   137 |       5 |        98 |
| `packages/shared/src/threadLinksCopy.ts`                                        | ready   |    37 |       2 |       100 |
| `apps/mobile/modules/t3-source-text/src/util.ts`                                | ready   |    75 |       1 |       100 |
| `apps/mobile/src/test-fixtures.ts`                                              | ready   |    69 |       2 |       100 |
| `apps/server/src/claudeModelOptions.ts`                                         | ready   |    75 |       1 |       100 |
| `apps/server/src/textGeneration/testing/`                                       | ready   |    95 |       0 |        91 |
| `apps/web/src/browserFaviconLogic.ts`                                           | ready   |   194 |       8 |        81 |
| `apps/web/src/pendingUserInput.ts`                                              | ready   |   157 |       6 |        93 |
| `apps/web/src/providerModels.ts`                                                | ready   |   121 |       8 |        99 |
| `apps/web/src/questionAttachments.ts`                                           | ready   |   205 |       8 |        85 |
| `infra/relay/src/clientConfig.ts`                                               | ready   |   107 |       4 |        72 |
| `infra/relay/src/persistence/`                                                  | ready   |   205 |       0 |        99 |
| `packages/client-runtime/src/environment/`                                      | ready   |    86 |       7 |        85 |
| `packages/client-runtime/src/feedbackRequest.ts`                                | ready   |   143 |       7 |        98 |
| `packages/client-runtime/src/issueList.ts`                                      | ready   |   301 |      11 |        81 |
| `packages/client-runtime/src/pullRequestLinkInput.ts`                           | ready   |   125 |       3 |        95 |
| `packages/client-runtime/src/pullRequestReactions.ts`                           | ready   |   165 |       7 |        94 |
| `packages/contracts/src/provider.ts`                                            | caution |    78 |       2 |        98 |
| `packages/provider-acp-registry/src/settings.ts`                                | ready   |    68 |       0 |       100 |
| `packages/shared/src/AgentScope.ts`                                             | ready   |   102 |       2 |        98 |
| `packages/shared/src/advertisedEndpoint.ts`                                     | ready   |    70 |       3 |       100 |
| `packages/shared/src/atomicWrite.ts`                                            | ready   |   113 |       2 |        90 |
| `packages/shared/src/backgroundActivitySettings.ts`                             | ready   |   247 |       6 |        96 |
| `packages/shared/src/codexArtifactTemplates.ts`                                 | ready   |   140 |       5 |        94 |
| `packages/shared/src/composerContextClipboard.ts`                               | ready   |    49 |       4 |        98 |
| `packages/shared/src/image.ts`                                                  | ready   |    57 |       3 |        89 |
| `packages/shared/src/nodeRuntime.ts`                                            | ready   |    80 |       3 |        93 |
| `packages/shared/src/oauthScope.ts`                                             | ready   |    62 |       5 |        97 |
| `packages/shared/src/promptLinks.ts`                                            | ready   |   214 |       9 |        78 |
| `packages/source-control-gitcafe/src/shared/`                                   | ready   |   124 |       3 |        97 |
| `apps/marketing/src/components/`                                                | keep    |    40 |       0 |       100 |
| `apps/server/src/persistence/testkit/`                                          | ready   |    49 |       1 |        96 |
| `apps/server/src/serverLogger.ts`                                               | ready   |    68 |       0 |        92 |
| `apps/web/src/composer-editor-mentions.ts`                                      | ready   |   193 |       3 |        88 |
| `apps/web/src/composer-text-direction.ts`                                       | ready   |    70 |       2 |        99 |
| `apps/web/src/confirmDialog.ts`                                                 | ready   |   112 |       7 |        89 |
| `apps/web/src/markdown-links.ts`                                                | ready   |   130 |       5 |        96 |
| `apps/web/src/projectIconOptions.ts`                                            | ready   |    90 |       3 |        92 |
| `apps/web/src/themeBackground.ts`                                               | ready   |   107 |       2 |        97 |
| `apps/web/src/threadNotifications.ts`                                           | ready   |   118 |       6 |        81 |
| `apps/web/src/threadSelectionStore.ts`                                          | caution |    98 |       1 |        80 |
| `apps/web/src/worktreeRepositoryChoiceStore.ts`                                 | ready   |    72 |       5 |        98 |
| `infra/task-cache/vendor/vite-plus-remote-cache-cloudflare/src/observations.ts` | ready   |    39 |       2 |        96 |
| `packages/client-runtime/src/pullRequestDiffFold.ts`                            | ready   |    62 |       4 |       100 |
| `packages/client-runtime/src/pullRequestQuery.ts`                               | ready   |   227 |       5 |        73 |
| `packages/client-runtime/src/sideThread.ts`                                     | ready   |    63 |       5 |       100 |
| `packages/client-runtime/src/threadReference.ts`                                | ready   |    63 |       2 |       100 |
| `packages/contracts/src/threadPullRequest.ts`                                   | ready   |   110 |       0 |        96 |
| `packages/contracts/src/workspaceFolders.ts`                                    | caution |   115 |       2 |        97 |
| `packages/provider-opencode/src/settings.ts`                                    | ready   |    60 |       0 |       100 |
| `packages/shared/src/agentTools.ts`                                             | ready   |    62 |       4 |       100 |
| `packages/shared/src/changedFileKind.ts`                                        | ready   |    91 |       3 |        92 |
| `packages/shared/src/claudeCompaction.ts`                                       | ready   |    31 |       3 |        97 |
| `packages/shared/src/composerContextLegacy.ts`                                  | caution |   402 |       1 |        47 |
| `packages/shared/src/connectAuth.ts`                                            | ready   |    65 |       4 |       100 |
| `packages/shared/src/filePreview.ts`                                            | ready   |   250 |      11 |        80 |
| `packages/shared/src/projectMonogram.ts`                                        | ready   |    55 |       2 |        95 |
| `packages/source-control-bitbucket/src/shared/`                                 | ready   |   178 |       0 |        94 |
| `scripts/setup-worktree.ts`                                                     | ready   |    95 |       0 |        90 |
| `apps/server/src/binCli.ts`                                                     | ready   |   136 |       2 |        91 |
| `apps/server/src/mcp/toolkits/feedback/`                                        | ready   |    76 |       0 |        94 |
| `apps/server/src/mcp/toolkits/previewControls/`                                 | ready   |    93 |       0 |        89 |
| `apps/web/src/commandPaletteStore.ts`                                           | keep    |    61 |       0 |        98 |
| `apps/web/src/desktopAppActivation.ts`                                          | caution |   109 |       1 |        94 |
| `apps/web/src/observability/`                                                   | ready   |   142 |       3 |        93 |
| `apps/web/src/panelAnimations.ts`                                               | keep    |    56 |       0 |       100 |
| `infra/relay/src/previewTunnelSweep.ts`                                         | ready   |   149 |       1 |        86 |
| `infra/task-cache/vendor/vite-plus-remote-cache-cloudflare/src/streams.ts`      | ready   |   131 |       5 |        81 |
| `packages/client-runtime/src/delayedStatus.ts`                                  | caution |    59 |       3 |       100 |
| `packages/client-runtime/src/modelTraits.ts`                                    | ready   |   183 |       8 |        91 |
| `packages/client-runtime/src/threadPullRequestCompatibility.ts`                 | ready   |    52 |       3 |       100 |
| `packages/contracts/src/browserProfile.ts`                                      | ready   |    47 |       3 |        94 |
| `packages/contracts/src/filesystem.ts`                                          | caution |    77 |       1 |        96 |
| `packages/contracts/src/guestShare.ts`                                          | ready   |    95 |       3 |        94 |
| `packages/secret-provider-onepassword/src/server/`                              | ready   |   105 |       0 |        94 |
| `packages/shared/src/appImageRuntimeEnv.ts`                                     | ready   |    51 |       1 |       100 |
| `packages/shared/src/hostClassification.ts`                                     | ready   |   166 |       9 |        85 |
| `packages/shared/src/markdownTaskList.ts`                                       | ready   |    57 |       1 |        87 |
| `packages/shared/src/orchestrationV2PendingBackgroundWork.ts`                   | ready   |   303 |       8 |        87 |
| `packages/shared/src/projectScripts.ts`                                         | ready   |    57 |       6 |       100 |
| `packages/shared/src/relayJwt.ts`                                               | ready   |   115 |       4 |        95 |
| `packages/shared/src/schemaYaml.ts`                                             | ready   |    52 |       1 |       100 |
| `packages/shared/src/speech.ts`                                                 | ready   |   199 |       7 |        89 |
| `packages/shared/src/usageFormatCopy.ts`                                        | ready   |    55 |       3 |       100 |
| `packages/source-control-forgejo/src/shared/`                                   | ready   |   157 |       0 |        88 |
| `apps/mobile/src/features/settings/lib/`                                        | ready   |    48 |       1 |       100 |
| `apps/server/src/mcp/toolkits/message/`                                         | ready   |    46 |       0 |       100 |
| `apps/server/src/mcp/toolkits/theme/`                                           | ready   |   150 |       0 |        92 |
| `apps/server/src/outboundHttp.ts`                                               | ready   |    45 |       5 |       100 |
| `apps/web/src/composer-markdown-source.ts`                                      | ready   |   539 |       1 |        71 |
| `apps/web/src/types.ts`                                                         | ready   |    92 |       3 |        93 |
| `apps/web/src/versionSkew.ts`                                                   | ready   |   149 |      10 |        91 |
| `infra/task-cache/vendor/vite-plus-remote-cache-cloudflare/src/auth.ts`         | ready   |   165 |       2 |        83 |
| `packages/client-runtime/src/clock.ts`                                          | ready   |   157 |       5 |        84 |
| `packages/contracts/src/keybindings.ts`                                         | caution |   214 |       1 |        91 |
| `packages/contracts/src/secretRequest.ts`                                       | ready   |    72 |       2 |        95 |
| `packages/shared/src/dpop.ts`                                                   | ready   |   180 |       3 |        92 |
| `packages/shared/src/threadFindText.ts`                                         | ready   |   233 |       2 |        86 |
| `scripts/merge-release-update-manifests.ts`                                     | ready   |   123 |       0 |        79 |
| `scripts/merge-update-manifests.ts`                                             | ready   |    99 |       3 |        92 |
| `apps/marketing/scripts/`                                                       | ready   |    21 |       0 |       100 |
| `apps/mobile/plugins/lib/`                                                      | ready   |    52 |       1 |        96 |
| `apps/server/src/cliCompileCache.ts`                                            | ready   |    21 |       1 |       100 |
| `apps/server/src/mcp/toolkits/worktree/`                                        | ready   |   136 |       0 |        91 |
| `apps/server/src/testUtils/`                                                    | ready   |   147 |       2 |        79 |
| `apps/web/src/composer-undo-grouping.ts`                                        | ready   |    39 |       4 |       100 |
| `apps/web/src/hostedPairing.ts`                                                 | ready   |    74 |       6 |        92 |
| `apps/web/src/keyboardLayout.ts`                                                | ready   |    37 |       2 |       100 |
| `apps/web/src/linkedThreadSurface.ts`                                           | ready   |    56 |       4 |        97 |
| `apps/web/src/markdownFileHostPath.ts`                                          | ready   |    43 |       3 |       100 |
| `apps/web/src/worktreeLayoutApproval.ts`                                        | ready   |   122 |       4 |        87 |
| `infra/task-cache/src/runHook.ts`                                               | ready   |    37 |       0 |       100 |
| `packages/client-runtime/src/providerSkills.ts`                                 | ready   |   313 |      12 |        89 |
| `packages/client-runtime/src/pullRequestMarkdown.ts`                            | ready   |   463 |       4 |        56 |
| `packages/client-runtime/src/pullRequestProjectFilter.ts`                       | ready   |    48 |       1 |        97 |
| `packages/client-runtime/src/webhookAddress.ts`                                 | ready   |    37 |       1 |       100 |
| `packages/contracts/src/acpRegistry.ts`                                         | ready   |   318 |       3 |        91 |
| `packages/contracts/src/providerSetup.ts`                                       | caution |   227 |       1 |        90 |
| `packages/effect-acp/src/compat.ts`                                             | ready   |   427 |       0 |        91 |
| `packages/provider-pi/src/settings.ts`                                          | ready   |    38 |       0 |       100 |
| `packages/shared/src/DrainableWorker.ts`                                        | ready   |    55 |       0 |        97 |
| `packages/shared/src/mcpApp.ts`                                                 | ready   |   239 |      17 |        69 |
| `packages/shared/src/orchestrationV2DedupedBodies.ts`                           | ready   |   155 |       6 |        91 |
| `packages/shared/src/orchestrationV2ThreadError.ts`                             | ready   |   132 |       9 |        97 |
| `packages/shared/src/path.ts`                                                   | ready   |   191 |      20 |        67 |
| `packages/shared/src/png.ts`                                                    | ready   |    19 |       1 |       100 |
| `packages/shared/src/toolActivity.ts`                                           | ready   |   469 |      13 |        82 |
| `packages/shared/src/usageFormat.ts`                                            | ready   |   303 |      13 |        80 |
| `scripts/apply-web-brand-assets.ts`                                             | ready   |    66 |       0 |        93 |
| `apps/server/src/launcherWatch.ts`                                              | caution |    51 |       1 |        95 |
| `apps/server/src/mcp/toolkits/html/`                                            | ready   |   200 |       0 |        88 |
| `apps/server/src/mcp/toolkits/workflow/`                                        | ready   |   200 |       0 |        89 |
| `apps/server/src/provider/testUtils/`                                           | ready   |    28 |       1 |       100 |
| `apps/web/src/clientPersistenceStorage.ts`                                      | ready   |    31 |       3 |       100 |
| `apps/web/src/components/permissions/`                                          | keep    |   127 |       0 |        88 |
| `apps/web/src/modelSelection.ts`                                                | ready   |   419 |      10 |        84 |
| `apps/web/src/promptStashStore.ts`                                              | ready   |   208 |       2 |        84 |
| `apps/web/src/providerInstances.ts`                                             | ready   |   262 |      13 |        83 |
| `apps/web/src/sidebarPendingFileDropStore.ts`                                   | ready   |    47 |       1 |        96 |
| `apps/web/src/threadRepositoryPinsStore.ts`                                     | ready   |    36 |       1 |        98 |
| `apps/web/src/threadRoutes.ts`                                                  | ready   |   118 |       8 |        87 |
| `apps/web/src/threadSync.ts`                                                    | ready   |    34 |       2 |       100 |
| `apps/web/src/worktreeCleanup.ts`                                               | ready   |    33 |       2 |       100 |
| `evals/shared/`                                                                 | ready   |    48 |       1 |        97 |
| `infra/task-cache/src/nativeHook.js`                                            | ready   |    28 |       1 |       100 |
| `packages/client-runtime/src/projectFaviconCache.ts`                            | caution |   231 |       2 |        77 |
| `packages/client-runtime/src/pullRequestChecks.ts`                              | ready   |    33 |       2 |       100 |
| `packages/contracts/src/providerInstance.ts`                                    | ready   |    97 |       2 |        89 |
| `packages/contracts/src/workflow.ts`                                            | ready   |   227 |       3 |        87 |
| `packages/provider-fx/src/settings.ts`                                          | ready   |    30 |       0 |       100 |
| `packages/provider-kiro/src/settings.ts`                                        | ready   |    30 |       0 |       100 |
| `packages/provider-muse/src/settings.ts`                                        | ready   |    29 |       0 |       100 |
| `packages/secret-provider-core/src/server/`                                     | ready   |   177 |       3 |        81 |
| `packages/secret-provider-onepassword/src/shared/`                              | ready   |    30 |       0 |       100 |
| `packages/shared/src/KeyedLock.ts`                                              | ready   |    69 |       0 |        91 |
| `packages/shared/src/Struct.ts`                                                 | caution |    18 |       1 |        96 |
| `packages/shared/src/git.ts`                                                    | ready   |   374 |      17 |        57 |
| `packages/shared/src/orchestrationTiming.ts`                                    | ready   |    34 |       2 |       100 |
| `packages/shared/src/otelEnvironment.ts`                                        | ready   |   377 |       5 |        87 |
| `packages/shared/src/relayTracing.ts`                                           | ready   |   185 |       5 |        88 |
| `packages/source-control-gitlab/src/shared/`                                    | ready   |   216 |       1 |        77 |
| `scripts/i18n-check.ts`                                                         | ready   |    25 |       0 |       100 |
| `scripts/mock-update-server.ts`                                                 | ready   |   138 |       1 |        88 |
| `scripts/update-release-package-versions.ts`                                    | caution |   162 |       3 |        85 |
| `apps/desktop/gnome-extension/`                                                 | ready   |   419 |       5 |        86 |
| `apps/marketing/src/layouts/`                                                   | keep    |   121 |       0 |       100 |
| `apps/marketing/src/lib/`                                                       | ready   |   381 |      10 |        83 |
| `apps/server/src/attachmentPaths.ts`                                            | ready   |    23 |       2 |       100 |
| `apps/server/src/bootstrap.ts`                                                  | caution |   215 |       4 |        87 |
| `apps/server/src/entrypoint.ts`                                                 | ready   |    22 |       1 |       100 |
| `apps/server/src/provider/testing/`                                             | ready   |   129 |       0 |        99 |
| `apps/server/src/socketHeartbeat.ts`                                            | ready   |    20 |       1 |       100 |
| `apps/server/src/utils/`                                                        | ready   |    34 |       0 |        97 |
| `apps/server/src/watchDirectoryReplacements.ts`                                 | ready   |   184 |       2 |        85 |
| `apps/web/src/pierre-icons.ts`                                                  | ready   |   327 |       6 |        83 |
| `apps/web/src/previewMiniPlayerStore.ts`                                        | ready   |   141 |       3 |        86 |
| `apps/web/src/remoteOpen.ts`                                                    | ready   |   180 |       7 |        77 |
| `infra/relay/src/Config.ts`                                                     | ready   |    68 |       2 |        89 |
| `infra/task-cache/src/Savings.ts`                                               | caution |   131 |       3 |        85 |
| `packages/client-runtime/src/imageAttachmentSize.ts`                            | ready   |    20 |       2 |       100 |
| `packages/client-runtime/src/pullRequestReferences.ts`                          | ready   |    20 |       2 |       100 |
| `packages/client-runtime/src/queuedRunEdit.ts`                                  | ready   |   164 |       4 |        86 |
| `packages/client-runtime/src/threadPullRequests.ts`                             | ready   |    26 |       0 |       100 |
| `packages/contracts/src/composerContext.ts`                                     | ready   |   285 |       0 |        86 |
| `packages/contracts/src/environment.ts`                                         | ready   |   227 |       2 |        85 |
| `packages/contracts/src/orchestrationProject.ts`                                | ready   |    24 |       0 |       100 |
| `packages/contracts/src/resourceTelemetry.ts`                                   | ready   |   587 |       4 |        87 |
| `packages/contracts/src/scheduledTask.ts`                                       | ready   |   362 |       3 |        84 |
| `packages/contracts/src/sourceControl.ts`                                       | caution |   238 |       3 |        87 |
| `packages/provider-core/src/client.ts`                                          | ready   |    67 |       2 |        97 |
| `packages/provider-cursor/src/settings.ts`                                      | ready   |    25 |       0 |       100 |
| `packages/provider-testing/src/replayWorkspace.ts`                              | ready   |    89 |       2 |        82 |
| `packages/shared/src/KeyedCoalescingWorker.ts`                                  | ready   |    98 |       0 |        87 |
| `packages/shared/src/chatList.ts`                                               | caution |    35 |       1 |       100 |
| `packages/shared/src/commandOutput.ts`                                          | ready   |    27 |       1 |       100 |
| `packages/shared/src/desktopReadinessProof.ts`                                  | ready   |    25 |       0 |       100 |
| `packages/shared/src/diffExcerpt.ts`                                            | ready   |    53 |       2 |       100 |
| `packages/shared/src/markdownHast.ts`                                           | ready   |   241 |       4 |        78 |
| `packages/shared/src/markdownScriptPunctuationAutolinks.ts`                     | ready   |   162 |       2 |        73 |
| `packages/shared/src/pullRequestAnchor.ts`                                      | ready   |   202 |       6 |        73 |
| `packages/shared/src/relayUrl.ts`                                               | ready   |    21 |       2 |       100 |
| `packages/shared/src/remote.ts`                                                 | ready   |   231 |      13 |        85 |
| `packages/shared/src/t3ProjectFile.ts`                                          | ready   |    22 |       2 |       100 |
| `packages/shared/src/themePreview.ts`                                           | ready   |   131 |       1 |        92 |
| `packages/source-control-azure-devops/src/shared/`                              | ready   |   340 |       0 |        79 |
| `packages/ssh/src/errors.ts`                                                    | caution |    54 |       8 |        92 |
| `scripts/build-npm-launcher.ts`                                                 | ready   |   115 |       2 |        82 |
| `apps/server/src/codexModelOptions.ts`                                          | ready   |    13 |       1 |       100 |
| `apps/server/src/mcp/toolkits/attachment/`                                      | ready   |   212 |       1 |        83 |
| `apps/server/src/provider/testFixtures/`                                        | ready   |   227 |       0 |        93 |
| `apps/server/src/review/`                                                       | caution |   135 |       1 |        83 |
| `apps/server/src/scheduling/`                                                   | ready   |    79 |       2 |        84 |
| `apps/server/src/serverLifecycleEvents.ts`                                      | caution |    59 |       1 |        90 |
| `apps/server/src/serverRuntimeState.ts`                                         | ready   |   186 |       4 |        84 |
| `apps/web/src/AppRoot.tsx`                                                      | keep    |    17 |       0 |       100 |
| `apps/web/src/commandPaletteBus.ts`                                             | ready   |    37 |       2 |        96 |
| `apps/web/src/editorPreferences.ts`                                             | ready   |   142 |       4 |        84 |
| `apps/web/src/router.ts`                                                        | ready   |    17 |       1 |       100 |
| `apps/web/src/settleAndAdvance.ts`                                              | ready   |    14 |       2 |       100 |
| `apps/web/src/sidebarProjectGrouping.ts`                                        | ready   |   240 |       8 |        76 |
| `evals/pr-content/`                                                             | ready   |   198 |       2 |        79 |
| `infra/task-cache/src/WriterRegistry.ts`                                        | ready   |   118 |       2 |        75 |
| `infra/task-cache/vendor/vite-plus-remote-cache-cloudflare/src/multipart.ts`    | ready   |   116 |       3 |        64 |
| `oxlint-plugin-t3code/index.ts`                                                 | ready   |    80 |       0 |        98 |
| `packages/client-runtime/src/connectDeviceNotices.ts`                           | ready   |    12 |       1 |       100 |
| `packages/client-runtime/src/providerClients.ts`                                | ready   |    78 |       2 |       100 |
| `packages/client-runtime/src/scheduledTaskTimeZone.ts`                          | ready   |    18 |       1 |       100 |
| `packages/client-runtime/src/workspaceBasenameLookup.ts`                        | ready   |   224 |       7 |        68 |
| `packages/client-runtime/src/worktreeSetup.ts`                                  | ready   |    67 |       4 |        96 |
| `packages/contracts/src/git.ts`                                                 | caution |   462 |       4 |        84 |
| `packages/effect-acp/src/_internal/`                                            | ready   |   183 |      10 |        83 |
| `packages/effect-acp/src/schema.ts`                                             | ready   |    12 |       0 |       100 |
| `packages/shared/src/Net.ts`                                                    | ready   |   206 |       4 |        82 |
| `packages/shared/src/appLinks.ts`                                               | ready   |    18 |       1 |       100 |
| `packages/shared/src/mediaPreview.ts`                                           | ready   |   112 |       7 |        74 |
| `packages/shared/src/previewViewport.ts`                                        | ready   |   168 |       1 |        99 |
| `packages/shared/src/relaySigning.ts`                                           | ready   |    16 |       1 |       100 |
| `packages/shared/src/releaseResource.ts`                                        | ready   |    19 |       2 |       100 |
| `packages/shared/src/terminalLabelsCopy.ts`                                     | ready   |    18 |       2 |       100 |
| `packages/shared/src/textDirection.ts`                                          | ready   |    44 |       3 |        90 |
| `packages/source-control-github/src/shared/`                                    | ready   |   281 |       4 |        76 |
| `packages/ssh/src/auth.ts`                                                      | caution |   254 |       3 |        82 |
| `scripts/check-changed-command.ts`                                              | ready   |    13 |       1 |       100 |
| `scripts/prepare-server-compile-cache.cjs`                                      | ready   |    66 |       0 |        96 |
| `scripts/profile-startup.mjs`                                                   | ready   |   154 |       0 |        93 |
| `apps/desktop/src/speech/`                                                      | caution |   173 |       1 |        77 |
| `apps/server/src/attachmentStore.ts`                                            | ready   |   289 |      15 |        64 |
| `apps/server/src/vcs/testing/`                                                  | caution |   144 |       1 |        81 |
| `apps/web/src/bootstrap.ts`                                                     | ready   |     8 |       0 |       100 |
| `apps/web/src/branding.ts`                                                      | ready   |    30 |       0 |        94 |
| `apps/web/src/closedViewStore.ts`                                               | ready   |   169 |       0 |        80 |
| `apps/web/src/composerHandleContext.ts`                                         | keep    |     7 |       0 |       100 |
| `apps/web/src/fileContextMenu.ts`                                               | ready   |   219 |       3 |        80 |
| `apps/web/src/reviewCommentContext.ts`                                          | ready   |   470 |       9 |        68 |
| `apps/web/src/useNativeFileDrag.ts`                                             | keep    |    47 |       0 |        91 |
| `infra/relay/src/deploymentConfig.ts`                                           | ready   |   116 |      11 |        76 |
| `infra/task-cache/src/Cleanup.ts`                                               | ready   |    10 |       0 |       100 |
| `infra/task-cache/src/deploymentConfig.ts`                                      | ready   |    36 |       0 |        93 |
| `native/kde-snap-shot/src/`                                                     | ready   |    68 |       0 |       100 |
| `packages/client-runtime/src/listFormat.ts`                                     | ready   |    30 |       1 |        96 |
| `packages/client-runtime/src/markdownImages.ts`                                 | ready   |    11 |       1 |       100 |
| `packages/client-runtime/src/scheduledTaskWebhook.ts`                           | ready   |   115 |       6 |        93 |
| `packages/client-runtime/src/uploadProgress.ts`                                 | ready   |     5 |       1 |       100 |
| `packages/contracts/src/modelSelection.ts`                                      | ready   |    47 |       0 |        90 |
| `packages/contracts/src/speech.ts`                                              | caution |   321 |       1 |        83 |
| `packages/effect-codex-app-server/src/_internal/`                               | ready   |   210 |       7 |        75 |
| `packages/effect-codex-app-server/src/schema.ts`                                | ready   |     4 |       0 |       100 |
| `packages/shared/src/HostProcess.ts`                                            | caution |   115 |       1 |        83 |
| `packages/shared/src/markdownFrontmatter.ts`                                    | ready   |     5 |       1 |       100 |
| `packages/shared/src/qrCode.ts`                                                 | caution |   609 |       2 |        65 |
| `packages/shared/src/telemetryId.ts`                                            | ready   |     5 |       2 |       100 |
| `packages/shared/src/threadPullRequests.ts`                                     | ready   |    71 |       4 |       100 |
| `packages/shared/src/usageMerge.ts`                                             | ready   |   570 |       4 |        72 |
| `packages/source-control-cursor-origin/src/shared/`                             | ready   |    85 |       1 |        87 |
| `packages/source-control-testing/src/fakeSourceControlDriver.ts`                | ready   |   115 |       4 |        97 |
| `packages/ssh/src/launcherTestHarness.ts`                                       | ready   |   243 |       1 |        80 |
| `apps/marketing/src/pages/`                                                     | keep    |   193 |       0 |        95 |
| `apps/server/src/claudeHistoryWorker.ts`                                        | ready   |    33 |       1 |        91 |
| `apps/server/src/mcpServerSecrets.ts`                                           | ready   |   264 |       5 |        82 |
| `apps/server/src/startupAccess.ts`                                              | ready   |   233 |       9 |        74 |
| `apps/web/src/appearanceFonts.ts`                                               | ready   |   298 |       9 |        73 |
| `apps/web/src/branding.logic.ts`                                                | ready   |    68 |       6 |        98 |
| `apps/web/src/components/terminal/`                                             | ready   |   273 |       5 |        78 |
| `apps/web/src/localApi.ts`                                                      | caution |    92 |       3 |        80 |
| `apps/web/src/localEnvironment.ts`                                              | ready   |     5 |       1 |        98 |
| `apps/web/src/textDirection.ts`                                                 | ready   |     1 |       0 |       100 |
| `apps/web/vercel.ts`                                                            | ready   |    69 |       0 |        98 |
| `infra/relay/src/WebCrypto.ts`                                                  | caution |     4 |       1 |        99 |
| `infra/task-cache/src/NativeClients.ts`                                         | caution |   173 |       3 |        76 |
| `infra/task-cache/src/telemetry.ts`                                             | ready   |   256 |       3 |        68 |
| `oxlint-plugin-t3code/utils.ts`                                                 | ready   |    49 |       3 |        95 |
| `packages/client-runtime/src/secretRequest.ts`                                  | ready   |   250 |      11 |        65 |
| `packages/contracts/src/applicationEvent.ts`                                    | ready   |   104 |       0 |        96 |
| `packages/contracts/src/assets.ts`                                              | caution |   305 |      15 |        80 |
| `packages/contracts/src/browserImport.ts`                                       | ready   |    91 |       0 |        95 |
| `packages/contracts/src/clientRpcPermissions.ts`                                | ready   |   129 |       1 |        95 |
| `packages/contracts/src/t3ProjectFile.ts`                                       | ready   |   167 |       0 |        94 |
| `packages/contracts/src/worktreeSetup.ts`                                       | ready   |    96 |       1 |        95 |
| `packages/effect-codex-app-server/src/errors.ts`                                | caution |   346 |       6 |        79 |
| `packages/provider-testing/src/replayGate.ts`                                   | caution |   108 |       1 |        84 |
| `packages/shared/src/preview.ts`                                                | ready   |   206 |       8 |        74 |
| `packages/shared/src/symlink.ts`                                                | ready   |    59 |       0 |        79 |
| `packages/shared/src/t3McpToolPresentationCopy.ts`                              | ready   |   133 |       1 |        95 |
| `packages/shared/src/toolOutput.ts`                                             | ready   |   395 |      13 |        71 |
| `rust/http-baseline/`                                                           | ready   |    41 |       0 |        94 |
| `scripts/mobile-behavior.ts`                                                    | ready   |   169 |       0 |        84 |
| `scripts/test-cached.ts`                                                        | ready   |   139 |       0 |        83 |
| `apps/marketing/src/pages/[...locale]/`                                         | keep    |   117 |       0 |        93 |
| `apps/marketing/vercel.ts`                                                      | ready   |    50 |       0 |       100 |
| `apps/server/schema/`                                                           | ready   |    68 |       0 |        97 |
| `apps/server/src/settingsSecrets.ts`                                            | ready   |   336 |       4 |        75 |
| `apps/web/src/diffPanelStore.ts`                                                | ready   |   295 |       4 |        79 |
| `apps/web/src/i18n/`                                                            | keep    |   112 |       0 |        75 |
| `infra/task-cache/src/Admission.ts`                                             | caution |    30 |       2 |        91 |
| `infra/task-cache/vendor/vite-plus-remote-cache-cloudflare/src/database.ts`     | ready   |   290 |       9 |        75 |
| `packages/client-runtime/src/handoffRequest.ts`                                 | ready   |    61 |       3 |        98 |
| `packages/client-runtime/src/linkBatch.ts`                                      | ready   |   243 |       9 |        76 |
| `packages/client-runtime/src/linkRequest.ts`                                    | ready   |   324 |      12 |        78 |
| `packages/contracts/src/background.ts`                                          | ready   |    95 |       0 |        93 |
| `packages/contracts/src/chatAttachment.ts`                                      | ready   |   223 |       3 |        75 |
| `packages/contracts/src/mcpApps.ts`                                             | caution |    81 |       1 |        93 |
| `packages/contracts/src/milestones.ts`                                          | ready   |   153 |       1 |        93 |
| `packages/contracts/src/providerRuntime.ts`                                     | ready   |   127 |       1 |        92 |
| `packages/shared/src/editor.ts`                                                 | ready   |   239 |       0 |        66 |
| `packages/shared/src/htmlRender.ts`                                             | ready   |   491 |      18 |        58 |
| `packages/shared/src/keybindings.ts`                                            | ready   |   378 |       5 |        80 |
| `packages/source-control-github/schema/`                                        | ready   |   197 |       0 |        94 |
| `scripts/mobile-native-static-check.ts`                                         | caution |   286 |       4 |        75 |
| `scripts/npm-launcher/`                                                         | ready   |   228 |       0 |        76 |
| `apps/mobile/src/features/triage/`                                              | ready   |   125 |       3 |        76 |
| `apps/server/src/bin.ts`                                                        | blocked |    57 |       0 |        82 |
| `apps/server/src/cliAuthFormat.ts`                                              | ready   |   222 |       5 |        91 |
| `apps/server/src/os-jank.ts`                                                    | ready   |   264 |       1 |        72 |
| `apps/web/src/browserFaviconStore.ts`                                           | ready   |   324 |       7 |        72 |
| `apps/web/src/env.ts`                                                           | ready   |     1 |       0 |        95 |
| `apps/web/src/keybindings.ts`                                                   | ready   |   485 |      31 |        71 |
| `apps/web/src/pierre-tree-theme.ts`                                             | keep    |    42 |       0 |       100 |
| `apps/web/src/projectIconColors.ts`                                             | ready   |   123 |       1 |        90 |
| `apps/web/src/rpc/`                                                             | keep    |   138 |       0 |        70 |
| `apps/web/src/textGenerators.ts`                                                | ready   |   290 |       9 |        75 |
| `packages/client-runtime/src/linkedThread.ts`                                   | ready   |   368 |       6 |        76 |
| `packages/contracts/src/agentSessions.ts`                                       | caution |    78 |       3 |        91 |
| `packages/contracts/src/baseSchemas.ts`                                         | ready   |   337 |      10 |        67 |
| `packages/contracts/src/editor.ts`                                              | ready   |   325 |      10 |        73 |
| `packages/contracts/src/pullRequestReviewGuide.ts`                              | ready   |    64 |       0 |        95 |
| `packages/contracts/src/remoteAccess.ts`                                        | ready   |    59 |       0 |        96 |
| `packages/contracts/src/settingsSecretValue.ts`                                 | ready   |   100 |       7 |        86 |
| `packages/contracts/src/terminal.ts`                                            | ready   |   546 |      18 |        61 |
| `packages/effect-acp/src/errors.ts`                                             | caution |   407 |       6 |        72 |
| `packages/provider-muse/src/client.ts`                                          | ready   |    46 |       0 |       100 |
| `packages/provider-testing/src/fakeCli.ts`                                      | ready   |    44 |       1 |       100 |
| `packages/shared/src/toolActivityCopy.ts`                                       | ready   |    46 |       3 |        99 |
| `packages/ssh/src/command.ts`                                                   | ready   |   424 |       8 |        73 |
| `scripts/notify-discord-release.ts`                                             | ready   |   374 |       4 |        67 |
| `scripts/profile-startup-modules.mjs`                                           | caution |   254 |       1 |        73 |
| `scripts/release-smoke.ts`                                                      | ready   |   373 |       0 |        88 |
| `scripts/smoke-desktop-app.ts`                                                  | ready   |   121 |       0 |        85 |
| `apps/mobile/modules/t3-source-text/src/SourceText.tsx`                         | keep    |    55 |       0 |        95 |
| `apps/mobile/src/features/settings/appearance/components/`                      | keep    |   197 |       0 |        88 |
| `apps/server/src/desktopUpdate/`                                                | caution |   283 |       2 |        74 |
| `apps/server/src/mcp/toolkits/preview/`                                         | ready   |   508 |       0 |        75 |
| `apps/web/src/components/search/`                                               | keep    |   489 |       0 |        66 |
| `apps/web/src/vscodeThemeImport.ts`                                             | ready   |   565 |       8 |        57 |
| `infra/task-cache/src/nativeRunHook.js`                                         | blocked |    60 |       0 |        88 |
| `infra/task-cache/src/preload.mjs`                                              | ready   |    37 |       0 |        99 |
| `infra/task-cache/vendor/vite-plus-remote-cache-cloudflare/src/fetch.ts`        | caution |   104 |       2 |        81 |
| `packages/contracts/src/agentTools.ts`                                          | ready   |   137 |       3 |        86 |
| `packages/contracts/src/managedPolicy.ts`                                       | ready   |   176 |      11 |        88 |
| `packages/contracts/src/model.ts`                                               | ready   |   178 |       0 |        84 |
| `packages/contracts/src/preview.ts`                                             | ready   |   366 |       6 |        70 |
| `packages/contracts/src/providerUsageLimits.ts`                                 | caution |   158 |       1 |        89 |
| `packages/contracts/src/relayClient.ts`                                         | caution |    59 |       1 |        93 |
| `packages/contracts/src/usage.ts`                                               | caution |   147 |       1 |        90 |
| `packages/effect-acp/src/rpc.ts`                                                | ready   |   357 |       0 |        88 |
| `packages/effect-codex-app-server/src/client.ts`                                | caution |   292 |       2 |        74 |
| `packages/provider-kiro/src/client.ts`                                          | ready   |    39 |       0 |       100 |
| `packages/provider-testing/src/TestProviderHost.ts`                             | caution |    84 |       2 |        84 |
| `packages/shared/src/model.ts`                                                  | ready   |   523 |      27 |        67 |
| `packages/shared/src/promptLinksCopy.ts`                                        | ready   |    43 |       2 |        99 |
| `packages/shared/src/threadFindBlockTags.ts`                                    | ready   |    38 |       0 |        99 |
| `packages/ssh/src/config.ts`                                                    | ready   |   389 |       1 |        54 |
| `scripts/mobile-audit.ts`                                                       | ready   |   449 |       0 |        68 |
| `scripts/resolve-previous-release-tag.ts`                                       | caution |   321 |       5 |        70 |
| `scripts/sync-reference-repos.ts`                                               | caution |   341 |       5 |        71 |
| `apps/mobile/src/features/shortcuts/`                                           | ready   |   243 |       8 |        70 |
| `apps/server/src/config.ts`                                                     | ready   |   273 |       5 |        73 |
| `apps/server/src/legacyServerOwner.ts`                                          | ready   |    30 |       2 |       100 |
| `apps/server/src/serverOwnership.ts`                                            | ready   |   271 |       4 |        70 |
| `apps/web/src/editorMenuIcons.tsx`                                              | keep    |    85 |       0 |        72 |
| `apps/web/src/providerAuthDelivery.ts`                                          | ready   |    73 |       1 |        89 |
| `apps/web/src/sourceControlPresentation.tsx`                                    | keep    |    51 |       0 |        95 |
| `apps/web/vite/`                                                                | ready   |   107 |       2 |        76 |
| `infra/task-cache/src/Cache.ts`                                                 | caution |   228 |       3 |        71 |
| `infra/task-cache/src/Summary.ts`                                               | ready   |    62 |       0 |        91 |
| `infra/task-cache/src/remoteCache.ts`                                           | ready   |    27 |       1 |       100 |
| `packages/client-runtime/src/preview/`                                          | ready   |   502 |       7 |        71 |
| `packages/contracts/src/agentFeedback.ts`                                       | caution |    71 |       1 |        90 |
| `packages/contracts/src/checkpointDiff.ts`                                      | caution |    65 |       2 |        91 |
| `packages/contracts/src/desktopAppActivation.ts`                                | ready   |    45 |       0 |        96 |
| `packages/contracts/src/desktopBrowser.ts`                                      | ready   |    42 |       0 |        97 |
| `packages/provider-acp-registry/src/testing.ts`                                 | ready   |    25 |       0 |       100 |
| `packages/provider-cursor/src/client.ts`                                        | ready   |    28 |       0 |       100 |
| `packages/shared/src/oauthCallback.ts`                                          | ready   |    27 |       2 |       100 |
| `scripts/check-changed.ts`                                                      | ready   |   514 |       4 |        60 |
| `scripts/generate-release-notes.ts`                                             | ready   |   350 |       4 |        58 |
| `apps/desktop/src/compileCache.ts`                                              | ready   |    19 |       0 |       100 |
| `apps/mobile/modules/t3-source-text/src/T3SourceTextRunNativeComponent.ts`      | ready   |    32 |       0 |        96 |
| `apps/server/src/AsarSafeFileSystem.ts`                                         | ready   |    54 |       0 |        92 |
| `apps/server/src/binMain.ts`                                                    | caution |    46 |       1 |        77 |
| `apps/server/src/mcp/toolkits/device/`                                          | ready   |   538 |       2 |        67 |
| `apps/server/src/mcp/toolkits/toolSearch/`                                      | ready   |    48 |       0 |        92 |
| `apps/server/src/serverActivation.ts`                                           | caution |    35 |       3 |        82 |
| `apps/server/src/triage/`                                                       | ready   |   517 |       7 |        70 |
| `apps/server/src/worktreesDirectory.ts`                                         | ready   |    83 |       3 |        80 |
| `apps/server/src/zipArchive.ts`                                                 | ready   |   107 |       0 |        85 |
| `apps/web/src/modelOrdering.ts`                                                 | ready   |    75 |       3 |        86 |
| `apps/web/src/shortcuts/`                                                       | ready   |   479 |       9 |        66 |
| `apps/web/src/uiStateStore.ts`                                                  | ready   |   365 |       8 |        62 |
| `infra/task-cache/src/protocol.ts`                                              | ready   |    17 |       0 |       100 |
| `infra/task-cache/vendor/vite-plus-remote-cache-cloudflare/src/cbor.ts`         | ready   |   141 |       6 |        86 |
| `packages/client-runtime/src/providerSubProviders.ts`                           | caution |    22 |       1 |        99 |
| `packages/client-runtime/src/pullRequestReply.ts`                               | ready   |    17 |       1 |       100 |
| `packages/contracts/src/desktopBootstrap.ts`                                    | ready   |    30 |       0 |        98 |
| `packages/contracts/src/guestStream.ts`                                         | ready   |    27 |       0 |        98 |
| `packages/contracts/src/providerPolicy.ts`                                      | ready   |    85 |       1 |        84 |
| `packages/effect-acp/src/agent.ts`                                              | caution |   545 |       3 |        69 |
| `packages/provider-acp-registry/src/client.ts`                                  | ready   |    18 |       0 |       100 |
| `packages/provider-fx/src/client.ts`                                            | ready   |    18 |       0 |       100 |
| `packages/provider-opencode/src/client.ts`                                      | ready   |    17 |       0 |       100 |
| `packages/provider-pi/src/client.ts`                                            | ready   |    20 |       0 |       100 |
| `packages/shared/src/codexArtifactTemplatesCopy.ts`                             | ready   |    21 |       1 |        99 |
| `packages/shared/src/envTrampoline.ts`                                          | ready   |    20 |       2 |       100 |
| `packages/shared/src/httpObservability.ts`                                      | ready   |    23 |       0 |        99 |
| `packages/shared/src/httpReadiness.ts`                                          | ready   |   145 |       0 |        85 |
| `packages/shared/src/serverSettings.ts`                                         | ready   |   676 |      10 |        75 |
| `packages/shared/src/t3McpToolPresentation.ts`                                  | ready   |   553 |       4 |        68 |
| `packages/shared/src/themePalettes.ts`                                          | ready   |   915 |       1 |        79 |
| `packages/shared/src/threadLinks.ts`                                            | caution |   495 |       9 |        21 |
| `scripts/prove-scenario.ts`                                                     | ready   |   335 |       2 |        69 |
| `apps/desktop/src/mac-permission-preload.ts`                                    | ready   |    15 |       0 |       100 |
| `apps/desktop/src/preview-pick-preload.ts`                                      | ready   |    11 |       0 |       100 |
| `apps/mobile/modules/t3-source-text/src/T3SourceTextNativeComponent.ts`         | ready   |    20 |       0 |        98 |
| `apps/mobile/src/features/observability/`                                       | keep    |   168 |       0 |        69 |
| `apps/server/src/httpCors.ts`                                                   | ready   |    12 |       0 |        99 |
| `apps/web/scripts/`                                                             | blocked |    60 |       0 |        82 |
| `apps/web/src/appInit.tsx`                                                      | keep    |   291 |       0 |        83 |
| `apps/web/src/appearanceContrast.ts`                                            | ready   |     9 |       1 |       100 |
| `apps/web/src/contextMenuFallback.ts`                                           | ready   |   611 |       3 |        72 |
| `apps/web/src/timestampFormat.ts`                                               | ready   |   402 |      16 |        67 |
| `evals/test-signal/`                                                            | ready   |   537 |       2 |        60 |
| `packages/client-runtime/src/mediaActions.ts`                                   | ready   |    12 |       1 |       100 |
| `packages/client-runtime/src/unconfirmedSideChatFork.ts`                        | ready   |    53 |       2 |        90 |
| `packages/contracts/src/assistantCitations.ts`                                  | ready   |    26 |       0 |        96 |
| `packages/contracts/src/composerContextClipboard.ts`                            | ready   |    17 |       0 |        98 |
| `packages/contracts/src/peerLink.ts`                                            | ready   |   196 |       5 |        82 |
| `packages/contracts/src/threadSearch.ts`                                        | caution |    42 |       1 |        92 |
| `packages/provider-kiro/src/testing.ts`                                         | ready   |    12 |       0 |       100 |
| `packages/provider-muse/src/testing.ts`                                         | ready   |    10 |       0 |       100 |
| `packages/provider-testing/src/replayTranscript.ts`                             | ready   |   150 |       5 |        77 |
| `packages/shared/src/codexMarkdownDirectives.ts`                                | ready   |   358 |       3 |        55 |
| `packages/shared/src/logging.ts`                                                | ready   |   376 |       4 |        58 |
| `packages/shared/src/orchestrationTimingCopy.ts`                                | ready   |    21 |       1 |        98 |
| `packages/shared/src/paletteSearchCopy.ts`                                      | ready   |    13 |       1 |       100 |
| `packages/shared/src/projectScriptsCopy.ts`                                     | ready   |    12 |       1 |       100 |
| `packages/shared/src/speechCopy.ts`                                             | ready   |    16 |       1 |       100 |
| `packages/shared/src/threadTranscript.ts`                                       | ready   |    15 |       1 |        99 |
| `packages/source-control-github/scripts/`                                       | ready   |   159 |       0 |        71 |
| `apps/desktop/src/boot.ts`                                                      | ready   |     2 |       0 |       100 |
| `apps/desktop/src/preview-pip-preload.ts`                                       | ready   |    14 |       0 |        98 |
| `apps/desktop/src/serverCompileCache.ts`                                        | ready   |     1 |       0 |       100 |
| `apps/marketing/src/pages/schema/`                                              | ready   |     6 |       1 |       100 |
| `apps/mobile/modules/t3-highlights/src/T3Highlights.nitro.ts`                   | ready   |     5 |       0 |       100 |
| `apps/mobile/modules/t3-source-text/index.ts`                                   | ready   |     1 |       0 |       100 |
| `apps/server/src/eventStreamResponse.ts`                                        | caution |    30 |       1 |        94 |
| `apps/server/src/rpcInitialItems.ts`                                            | caution |    12 |       1 |        98 |
| `apps/web/src/assets/`                                                          | ready   |   264 |       5 |        62 |
| `apps/web/src/editorLabels.ts`                                                  | ready   |    29 |       2 |        94 |
| `apps/web/src/guestPage.ts`                                                     | ready   |     4 |       1 |        99 |
| `apps/web/src/legalLinks.ts`                                                    | ready   |     1 |       0 |       100 |
| `apps/web/src/main.tsx`                                                         | keep    |    42 |       0 |        91 |
| `apps/web/src/navigationHistory.ts`                                             | keep    |    16 |       0 |        97 |
| `apps/web/src/workspaceTitlebar.ts`                                             | ready   |     2 |       0 |       100 |
| `evals/voice-cleanup/`                                                          | ready   |   225 |       0 |        76 |
| `infra/relay/src/accounts/`                                                     | ready   |   586 |       8 |        63 |
| `infra/relay/src/db.ts`                                                         | caution |    77 |       2 |        67 |
| `infra/relay/src/dbConfig.ts`                                                   | ready   |     4 |       1 |       100 |
| `infra/relay/src/queues.ts`                                                     | ready   |     9 |       0 |        98 |
| `infra/relay/src/t3chat/`                                                       | ready   |   146 |       5 |        66 |
| `infra/task-cache/src/flush.ts`                                                 | ready   |     2 |       0 |       100 |
| `infra/task-cache/src/protocolTypes.ts`                                         | ready   |    13 |       0 |        99 |
| `packages/client-runtime/src/diffCount.ts`                                      | ready   |     4 |       1 |       100 |
| `packages/client-runtime/src/savedViews.ts`                                     | ready   |    25 |       1 |        95 |
| `packages/contracts/src/device.ts`                                              | ready   |   629 |      10 |        77 |
| `packages/contracts/src/previewCapture.ts`                                      | caution |    30 |       1 |        94 |
| `packages/effect-codex-app-server/src/rpc.ts`                                   | ready   |     1 |       0 |       100 |
| `packages/provider-acp-registry/src/server.ts`                                  | ready   |     6 |       0 |       100 |
| `packages/provider-cursor/src/server.ts`                                        | ready   |     2 |       0 |       100 |
| `packages/provider-cursor/src/testing.ts`                                       | ready   |     7 |       0 |       100 |
| `packages/provider-fx/src/server.ts`                                            | ready   |     2 |       0 |       100 |
| `packages/provider-fx/src/testing.ts`                                           | ready   |     6 |       0 |       100 |
| `packages/provider-kiro/src/server.ts`                                          | ready   |     2 |       0 |       100 |
| `packages/provider-muse/src/server.ts`                                          | ready   |     3 |       0 |       100 |
| `packages/provider-opencode/src/server.ts`                                      | ready   |     2 |       0 |       100 |
| `packages/provider-opencode/src/testing.ts`                                     | ready   |     6 |       0 |       100 |
| `packages/provider-pi/src/server.ts`                                            | ready   |     2 |       0 |       100 |
| `packages/shared/src/Array.ts`                                                  | caution |     6 |       1 |       100 |
| `packages/shared/src/PtyAdapter.ts`                                             | ready   |    48 |       3 |        88 |
| `packages/shared/src/codexAuthCallback.ts`                                      | ready   |    93 |       3 |        81 |
| `packages/shared/src/devProxy.ts`                                               | ready   |     6 |       1 |       100 |
| `packages/shared/src/dpopCommon.ts`                                             | ready   |    18 |       1 |        97 |
| `packages/shared/src/mobileSourceMaps.ts`                                       | ready   |     7 |       1 |       100 |
| `packages/shared/src/windowsSystem.ts`                                          | ready   |     4 |       2 |       100 |
| `packages/source-control-testing/src/TestSourceControlHost.ts`                  | ready   |   188 |       4 |        80 |
| `packages/tailscale/src/index.ts`                                               | ready   |     1 |       0 |       100 |
| `scripts/knip-check.ts`                                                         | ready   |   175 |       0 |        81 |
| `scripts/sync-third-party-license-notices.ts`                                   | ready   |     4 |       0 |       100 |
| `scripts/verify-windows-desktop-artifact.ts`                                    | ready   |    39 |       0 |        91 |
| `apps/server/src/mcp/toolkits/environment/`                                     | ready   |   505 |       1 |        62 |
| `apps/server/src/mcp/toolkits/orchestrator/`                                    | ready   |   649 |       0 |        73 |
| `apps/server/src/noCopyOnWrite.ts`                                              | ready   |    22 |       2 |        93 |
| `apps/server/src/processRunner.ts`                                              | caution |   373 |       6 |        64 |
| `apps/web/src/epubPreviewMain.tsx`                                              | keep    |    31 |       0 |        91 |
| `apps/web/src/rightPanelLayout.ts`                                              | ready   |     2 |       0 |        98 |
| `infra/task-cache/src/resources.ts`                                             | ready   |    55 |       0 |        84 |
| `packages/client-runtime/src/mcpApps/`                                          | ready   |   522 |       4 |        60 |
| `packages/client-runtime/src/zip/`                                              | ready   |   398 |       5 |        56 |
| `packages/contracts/src/orchestratorMcp.ts`                                     | ready   |   972 |       4 |        74 |
| `packages/contracts/src/project.ts`                                             | caution |   536 |       6 |        63 |
| `packages/contracts/src/threadTags.ts`                                          | ready   |    13 |       0 |        97 |
| `packages/contracts/src/threadTitle.ts`                                         | ready   |    20 |       0 |        94 |
| `packages/contracts/src/vcs.ts`                                                 | caution |   260 |      10 |        79 |
| `packages/shared/src/assistantInsights.ts`                                      | ready   |     5 |       1 |        98 |
| `packages/shared/src/url.ts`                                                    | ready   |     7 |       1 |        97 |
| `scripts/knip-schemas.ts`                                                       | ready   |   290 |       0 |        60 |
| `scripts/mobile-audit/`                                                         | ready   |   615 |       9 |        68 |
| `scripts/mobile-e2e.ts`                                                         | ready   |   317 |       0 |        63 |
| `scripts/smoke-cli-archive.ts`                                                  | caution |   209 |       1 |        73 |
| `apps/desktop/src/main.ts`                                                      | ready   |   229 |       0 |        76 |
| `apps/mobile/src/features/diagnostics/`                                         | keep    |   296 |       0 |        51 |
| `apps/server/src/compileCache.ts`                                               | ready   |    19 |       0 |        93 |
| `apps/server/src/mcpApps/`                                                      | caution |   530 |       4 |        61 |
| `apps/web/src/composerPlaceholder.ts`                                           | ready   |     2 |       0 |        97 |
| `apps/web/src/contextMenuSource.ts`                                             | ready   |    27 |       2 |        90 |
| `apps/web/src/onboarding/`                                                      | keep    |   531 |       0 |        55 |
| `apps/web/src/previewStateStore.ts`                                             | ready   |   509 |      18 |        59 |
| `infra/relay/src/auth/`                                                         | caution |   454 |       5 |        61 |
| `infra/task-cache/vendor/vite-plus-remote-cache-cloudflare/src/store.ts`        | ready   |   125 |       1 |        83 |
| `packages/contracts/src/issue.ts`                                               | ready   |   510 |       6 |        77 |
| `packages/contracts/src/orchestrationDispatch.ts`                               | caution |    10 |       1 |        95 |
| `packages/contracts/src/previewAutomation.ts`                                   | caution |   945 |      19 |        72 |
| `packages/contracts/src/usageLimitSourceId.ts`                                  | ready   |     3 |       0 |        95 |
| `packages/shared/src/composerContextReferences.ts`                              | caution |   523 |      19 |        32 |
| `packages/shared/src/managedPolicyFile.ts`                                      | ready   |   516 |       5 |        56 |
| `scripts/export-android-icons.ts`                                               | caution |   192 |       1 |        76 |
| `scripts/resolve-nightly-release.ts`                                            | ready   |   217 |       7 |        71 |
| `scripts/sign-macos.ts`                                                         | ready   |     4 |       0 |        97 |
| `evals/thread-titles/`                                                          | ready   |   348 |       0 |        72 |
| `evals/workflow-authoring/`                                                     | caution |   587 |       1 |        55 |
| `infra/task-cache/src/observability.ts`                                         | ready   |   297 |       1 |        72 |
| `infra/task-cache/src/worker.ts`                                                | caution |   114 |       1 |        75 |
| `packages/effect-codex-app-server/src/protocol.ts`                              | ready   |   534 |       0 |        57 |
| `packages/source-control-definitions/src/registry.ts`                           | ready   |    41 |       0 |        99 |
| `apps/server/src/mcp/toolkits/issues/`                                          | caution |   642 |       6 |        67 |
| `apps/server/src/requestUrl.ts`                                                 | ready   |     8 |       1 |        91 |
| `infra/relay/src/monitoring.ts`                                                 | ready   |   386 |       1 |        71 |
| `infra/relay/src/zone.ts`                                                       | ready   |    66 |       0 |        77 |
| `infra/task-cache/vendor/vite-plus-remote-cache-cloudflare/src/admission.ts`    | caution |    53 |       1 |        88 |
| `packages/client-runtime/src/errors/`                                           | caution |   266 |      17 |        48 |
| `packages/contracts/src/pullRequest.ts`                                         | ready   |   870 |       4 |        69 |
| `packages/contracts/src/secretReference.ts`                                     | ready   |    17 |       0 |        89 |
| `apps/desktop/src/preload.ts`                                                   | ready   |   558 |       0 |        70 |
| `apps/mobile/index.ts`                                                          | ready   |    15 |       0 |        88 |
| `apps/mobile/src/features/updates/`                                             | ready   |   453 |       5 |        56 |
| `apps/server/src/milestones/`                                                   | caution |   584 |       2 |        50 |
| `packages/contracts/src/auth.ts`                                                | ready   |   591 |      13 |        52 |
| `packages/contracts/src/relay.ts`                                               | caution |  1202 |      17 |        66 |
| `packages/shared/src/usageLimits.ts`                                            | ready   |  1009 |      23 |        57 |
| `apps/desktop/src/permissions/`                                                 | caution |   379 |       4 |        49 |
| `apps/mobile/plugins/`                                                          | ready   |   862 |       0 |        57 |
| `apps/server/src/background/`                                                   | ready   |   593 |       4 |        50 |
| `apps/server/src/mcp/toolkits/thread/`                                          | ready   |   699 |       0 |        62 |
| `infra/relay/alchemy.run.ts`                                                    | ready   |    78 |       0 |        70 |
| `infra/task-cache/alchemy.run.ts`                                               | ready   |    27 |       0 |        83 |
| `infra/task-cache/vendor/vite-plus-remote-cache-cloudflare/src/limits.ts`       | ready   |    40 |       1 |        84 |
| `apps/server/src/environmentTheme.ts`                                           | caution |   483 |       5 |        48 |
| `infra/task-cache/vendor/vite-plus-remote-cache-cloudflare/src/index.ts`        | ready   |   118 |       0 |        79 |
| `packages/secret-provider-definitions/src/registry.ts`                          | ready   |     5 |       0 |       100 |
| `apps/server/src/orchestration-v2/legacy/`                                      | caution |   794 |       2 |        57 |
| `apps/web/src/markdown-clipboard.ts`                                            | caution |  1005 |       9 |        42 |
| `infra/relay/src/observability.ts`                                              | ready   |   267 |       2 |        59 |
| `packages/client-runtime/src/workflows.ts`                                      | caution |   868 |      33 |        39 |
| `packages/contracts/src/server.ts`                                              | ready   |   939 |      12 |        60 |
| `packages/shared/src/relayClient.ts`                                            | ready   |   660 |       6 |        54 |
| `scripts/build-cli-archive.ts`                                                  | ready   |   686 |       7 |        55 |
| `apps/desktop/src/i18n/`                                                        | ready   |    34 |       0 |        74 |
| `apps/mobile/src/features/prompt-links/`                                        | ready   |   641 |      15 |        56 |
| `apps/mobile/src/i18n/`                                                         | keep    |   160 |       0 |        49 |
| `apps/server/src/secrets/`                                                      | caution |   486 |       2 |        40 |
| `apps/server/src/serverRuntimeStartup.ts`                                       | ready   |   665 |       4 |        58 |
| `apps/web/src/terminalUiStateStore.ts`                                          | ready   |   777 |       2 |        50 |
| `infra/relay/scripts/`                                                          | ready   |   451 |       0 |        54 |
| `packages/shared/src/markdownLinks.ts`                                          | caution |   941 |      20 |        25 |
| `packages/shared/src/terminalOutput.ts`                                         | caution |  1212 |       8 |        25 |
| `apps/marketing/src/i18n/`                                                      | ready   |  1073 |       7 |        72 |
| `apps/server/src/mcp/toolkits/project/`                                         | ready   |   945 |       0 |        56 |
| `scripts/mobile-showcase-environment.ts`                                        | ready   |   549 |       1 |        55 |
| `apps/desktop/src/ssh/`                                                         | ready   |   648 |      15 |        54 |
| `apps/server/src/keybindings.ts`                                                | caution |   747 |       1 |        50 |
| `apps/server/src/persistence/Migrations/OrchestrationV2/`                       | ready   |   697 |       0 |        67 |
| `apps/server/src/checkpointing/`                                                | caution |   728 |       9 |        46 |
| `apps/server/src/diagnostics/`                                                  | caution |   670 |       8 |        46 |
| `apps/web/src/browserHistoryStore.ts`                                           | caution |   690 |      10 |        40 |
| `apps/web/src/components/promptLinks/`                                          | keep    |   818 |       0 |        50 |
| `apps/web/src/routeTree.gen.ts`                                                 | ready   |  1011 |       0 |        66 |
| `infra/task-cache/vendor/vite-plus-remote-cache-cloudflare/src/errors.ts`       | ready   |    39 |       5 |        81 |
| `packages/effect-acp/scripts/`                                                  | caution |   489 |       0 |        49 |
| `packages/shared/src/paletteSearch.ts`                                          | caution |  1252 |      14 |        20 |
| `apps/desktop/src/shell/`                                                       | caution |   803 |       3 |        43 |
| `apps/desktop/src/telemetry/`                                                   | caution |   674 |       2 |        46 |
| `infra/task-cache/scripts/`                                                     | caution |   539 |       0 |        44 |
| `packages/contracts/src/environmentHttp.ts`                                     | ready   |  1029 |      21 |        63 |
| `packages/effect-codex-app-server/src/replay.ts`                                | caution |   526 |       7 |        48 |
| `scripts/dev-runner.ts`                                                         | caution |   946 |      11 |        47 |
| `apps/desktop/src/ipc/`                                                         | caution |   706 |      10 |        44 |
| `apps/server/src/http.ts`                                                       | caution |   764 |       3 |        41 |
| `packages/shared/src/observability.ts`                                          | caution |   822 |      10 |        38 |
| `packages/tailscale/src/tailscale.ts`                                           | caution |   639 |      15 |        39 |
| `apps/desktop/scripts/`                                                         | caution |  1282 |      11 |        39 |
| `apps/mobile/src/features/settings/appearance/`                                 | keep    |   423 |       0 |        49 |
| `apps/web/src/environments/primary/`                                            | caution |   751 |      21 |        44 |
| `apps/web/src/openVsxThemes.ts`                                                 | caution |   840 |       2 |        34 |
| `apps/web/src/session-logic.ts`                                                 | caution |  1182 |      22 |        38 |
| `apps/mobile/src/features/settings/appearance/sections/`                        | keep    |   673 |       0 |        56 |
| `apps/web/src/components/guest/`                                                | keep    |  1037 |       0 |        40 |
| `apps/mobile/src/App.tsx`                                                       | keep    |   302 |       0 |        44 |
| `apps/server/src/relay/`                                                        | caution |   974 |       3 |        38 |
| `apps/web/src/components/media/`                                                | keep    |   693 |       0 |        38 |
| `packages/client-runtime/src/githubEmojiAliases.ts`                             | ready   |  1915 |       0 |        55 |
| `packages/provider-kiro/src/server/`                                            | caution |  1196 |       8 |        37 |
| `apps/desktop/src/settings/`                                                    | caution |  1084 |      14 |        39 |
| `apps/mobile/src/Stack.tsx`                                                     | keep    |   947 |       0 |        53 |
| `apps/mobile/src/features/pull-requests/guide/`                                 | keep    |   854 |       0 |        36 |
| `apps/web/src/components/clerk/`                                                | keep    |  1191 |       0 |        37 |
| `packages/contracts/src/rpc.ts`                                                 | caution |  2521 |       1 |        38 |
| `packages/effect-acp/src/client.ts`                                             | caution |  1379 |       2 |        39 |
| `packages/effect-acp/src/protocol.ts`                                           | caution |  1047 |       1 |        36 |
| `packages/shared/src/markdownPipeline.ts`                                       | caution |   505 |       3 |         8 |
| `apps/web/src/components/auth/`                                                 | keep    |  1012 |       0 |        37 |
| `infra/relay/src/mobileTelemetry/`                                              | caution |   984 |      13 |        20 |
| `infra/relay/src/worker.ts`                                                     | caution |   603 |       1 |        50 |
| `packages/client-runtime/src/authorization/`                                    | caution |  1147 |       7 |        36 |
| `packages/client-runtime/src/platform/`                                         | caution |   845 |      27 |        33 |
| `packages/client-runtime/src/t3ToolSummary.ts`                                  | caution |  2508 |       3 |        36 |
| `packages/contracts/src/settings.ts`                                            | caution |  1969 |      29 |        35 |
| `scripts/export-brand-icons.ts`                                                 | caution |   743 |       8 |        49 |
| `apps/server/src/guest/`                                                        | caution |  1180 |       8 |        32 |
| `apps/web/src/components/desktop/`                                              | keep    |  1014 |       0 |        33 |
| `packages/contracts/src/ipc.ts`                                                 | caution |  1260 |       0 |        48 |
| `apps/server/integration/`                                                      | caution |  1559 |      11 |        29 |
| `apps/server/src/issue/`                                                        | caution |  1420 |       8 |        28 |
| `apps/web/src/components/mcp/`                                                  | keep    |  1149 |       0 |        31 |
| `packages/shared/src/nodeSqliteClient.ts`                                       | caution |  1033 |       4 |        28 |
| `apps/mobile/src/features/archive/`                                             | keep    |   674 |       0 |        43 |
| `apps/web/src/routes/`                                                          | keep    |  1296 |       0 |        28 |
| `packages/issue-tracker-linear/src/server/`                                     | caution |  1512 |       2 |        27 |
| `packages/shared/src/markdownChunks.ts`                                         | caution |  1513 |       7 |         0 |
| `scripts/mobile-e2e/`                                                           | caution |  1018 |      17 |        26 |
| `apps/mobile/src/features/showcase/`                                            | keep    |   900 |       0 |        23 |
| `apps/server/src/server.ts`                                                     | caution |  1356 |       0 |        42 |
| `apps/web/src/markdown/`                                                        | caution |  1432 |      11 |         0 |
| `packages/provider-fx/src/server/`                                              | caution |  1548 |       9 |        21 |
| `packages/source-control-core/src/shared/`                                      | caution |  1199 |      20 |        30 |
| `scripts/metrics/core/`                                                         | caution |  1190 |      19 |        15 |
| `scripts/mobile-native-client.ts`                                               | caution |  1328 |       4 |        24 |
| `apps/server/src/observability/`                                                | caution |  1175 |      15 |        24 |
| `apps/web/src/components/cloud/`                                                | keep    |  1363 |       0 |        25 |
| `scripts/mobile-showcase.ts`                                                    | caution |  1563 |      18 |        17 |
| `apps/server/src/environment/`                                                  | caution |  1055 |       8 |        21 |
| `apps/server/src/feedback/`                                                     | caution |  1022 |      15 |        18 |
| `infra/relay/src/hooks/`                                                        | caution |  1060 |       9 |        18 |
| `packages/client-runtime/src/rpc/`                                              | caution |  1286 |      27 |        24 |
| `apps/mobile/scripts/`                                                          | blocked |  1052 |       0 |        14 |
| `evals/mcp-tool-use/`                                                           | caution |  7504 |      49 |         0 |
| `packages/client-runtime/src/operations/`                                       | caution |  1690 |      30 |        20 |
| `packages/client-runtime/src/voice-input/`                                      | caution |  1302 |      26 |        18 |
| `packages/shared/src/shell.ts`                                                  | caution |  1233 |      18 |        12 |
| `apps/mobile/src/features/diffs/`                                               | keep    |  1142 |       0 |        13 |
| `apps/server/src/peer/handoff/`                                                 | caution |  1381 |       9 |        19 |
| `apps/server/src/serverSettings.ts`                                             | caution |  1550 |       4 |        14 |
| `apps/web/src/components/pullRequest/guide/`                                    | keep    |  1566 |       0 |        18 |
| `apps/mobile/src/features/keyboard/`                                            | keep    |  1203 |       0 |        16 |
| `apps/server/src/serviceLauncher.ts`                                            | caution |  1518 |      13 |        14 |
| `apps/server/src/telemetry/`                                                    | caution |  1221 |      15 |        14 |
| `packages/effect-codex-app-server/scripts/`                                     | caution |   855 |       0 |        22 |
| `apps/mobile/src/features/devices/`                                             | keep    |  1024 |       0 |        13 |
| `apps/mobile/src/features/threads/git/`                                         | keep    |  1562 |       0 |        13 |
| `apps/server/src/htmlRender/`                                                   | caution |  1411 |       9 |         0 |
| `apps/web/src/rightPanelStore.ts`                                               | caution |  1495 |      14 |        12 |
| `packages/source-control-core/src/server/`                                      | caution |  2084 |      43 |         0 |
| `scripts/metrics/mobile/`                                                       | caution |  1525 |       8 |         7 |
| `apps/mobile/src/connection/`                                                   | caution |  1368 |       5 |        11 |
| `apps/server/src/storageCleanup.ts`                                             | caution |  2282 |       4 |         0 |
| `apps/web/src/composer-rich-text-doc.ts`                                        | caution |  1790 |      17 |         0 |
| `apps/web/src/themePalette.ts`                                                  | caution |  1686 |      49 |         5 |
| `packages/issue-tracker-jira/src/server/`                                       | caution |  1411 |       7 |         9 |
| `packages/source-control-cursor-origin/src/server/`                             | caution |  2119 |      17 |        10 |
| `scripts/metrics/server/`                                                       | caution |  3108 |      21 |         0 |
| `scripts/metrics/web/`                                                          | caution |  2797 |      15 |         0 |
| `apps/server/src/provider/acp/`                                                 | caution |  4080 |      41 |         0 |
| `apps/server/src/terminal/`                                                     | caution |  4481 |       8 |         0 |
| `apps/server/src/usage/`                                                        | caution |  4061 |      28 |         0 |
| `apps/web/src/components/files/`                                                | keep    | 17965 |       0 |         0 |
| `infra/relay/src/http/`                                                         | caution |  1725 |       4 |        10 |
| `packages/ssh/src/tunnel.ts`                                                    | caution |  2231 |       6 |        10 |
| `apps/mobile/src/lib/`                                                          | keep    | 12996 |       0 |         0 |
| `apps/server/src/policy/`                                                       | caution |  1740 |      20 |         0 |
| `apps/server/src/workspace/`                                                    | caution |  6260 |      49 |         0 |
| `packages/client-runtime/src/work-log/`                                         | caution |  6028 |      45 |         0 |
| `scripts/lib/`                                                                  | blocked |  2742 |       0 |         0 |
| `scripts/mobile-behavior/`                                                      | caution |  2638 |      20 |         0 |
| `apps/desktop/src/app/`                                                         | caution |  5787 |      62 |         0 |
| `apps/desktop/src/preview/BrowserImport/`                                       | caution |  1927 |      15 |         0 |
| `apps/desktop/src/wsl/`                                                         | caution |  1698 |      19 |         0 |
| `apps/mobile/src/features/review/`                                              | keep    |  5242 |       0 |         0 |
| `apps/server/src/preview/`                                                      | caution |  8535 |      51 |         0 |
| `apps/server/src/process/`                                                      | caution |  2489 |       8 |         0 |
| `apps/server/src/project/`                                                      | caution |  7753 |      42 |         0 |
| `apps/server/src/provider/`                                                     | caution | 19809 |     128 |         0 |
| `apps/server/src/provider/Drivers/`                                             | caution |  5754 |      22 |         0 |
| `apps/server/src/resourceTelemetry/`                                            | caution |  4227 |      42 |         0 |
| `apps/server/src/speech/`                                                       | blocked |  2908 |       0 |         0 |
| `apps/server/src/vcs/`                                                          | caution | 14325 |      33 |         0 |
| `apps/web/src/components/diffs/`                                                | keep    |  1732 |       0 |         1 |
| `apps/web/src/composerDraftStore.ts`                                            | caution |  4742 |      28 |         0 |
| `apps/web/src/lib/`                                                             | keep    |  8863 |       0 |         0 |
| `packages/client-runtime/src/device/`                                           | caution |  4333 |      39 |         0 |
| `packages/provider-opencode/src/server/v2/`                                     | caution |  6568 |       9 |         0 |
| `packages/source-control-forgejo/src/server/`                                   | caution |  3712 |      25 |         0 |
| `scripts/build-desktop-artifact.ts`                                             | caution |  3923 |      68 |         0 |
| `apps/desktop/src/preview/`                                                     | caution | 10906 |      58 |         0 |
| `apps/desktop/src/snapShot/`                                                    | caution |  6639 |      59 |         0 |
| `apps/mobile/src/features/files/`                                               | keep    |  5397 |       0 |         0 |
| `apps/mobile/src/features/sharing/`                                             | keep    |  1227 |       0 |         0 |
| `apps/mobile/src/features/workflows/`                                           | keep    |  1814 |       0 |         3 |
| `apps/mobile/src/state/`                                                        | keep    | 13802 |       0 |         0 |
| `apps/server/scripts/`                                                          | caution |  9233 |      32 |         0 |
| `apps/server/src/cli/`                                                          | caution |  9934 |      87 |         0 |
| `apps/server/src/device/`                                                       | caution |  8175 |      32 |         0 |
| `apps/server/src/mcp/`                                                          | caution |  9505 |      86 |         0 |
| `apps/server/src/mcp/toolkits/pullRequests/`                                    | caution |  2259 |      12 |         0 |
| `apps/server/src/orchestration-v2/`                                             | caution | 67204 |     321 |         0 |
| `apps/server/src/orchestration-v2/Adapters/`                                    | caution | 31807 |      79 |         0 |
| `apps/server/src/workflows/`                                                    | blocked |  7757 |       0 |         0 |
| `apps/web/src/speech/`                                                          | keep    |  2240 |       0 |         0 |
| `apps/web/src/state/`                                                           | keep    |  6164 |       0 |         0 |
| `apps/web/src/terminal/ghostty/`                                                | caution |  4481 |      25 |         0 |
| `packages/client-runtime/src/state/`                                            | caution | 29145 |     521 |         0 |
| `packages/provider-acp-registry/src/server/`                                    | caution |  7166 |      38 |         0 |
| `packages/provider-acp/src/server/`                                             | caution | 18305 |      67 |         0 |
| `packages/provider-core/src/server/`                                            | caution |  8899 |     156 |         0 |
| `packages/provider-opencode/src/server/`                                        | caution |  9609 |      54 |         0 |
| `packages/provider-pi/src/server/`                                              | caution |  7546 |      18 |         0 |
| `packages/source-control-azure-devops/src/server/`                              | caution |  4987 |      45 |         0 |
| `packages/source-control-gitcafe/src/server/`                                   | caution |  3318 |      24 |         0 |
| `packages/source-control-gitlab/src/server/`                                    | caution |  8253 |      81 |         0 |
| `packages/source-control-tanstack-source/src/server/`                           | caution |  3226 |      30 |         0 |
| `apps/desktop/src/backend/`                                                     | caution |  4050 |      27 |         0 |
| `apps/desktop/src/electron/`                                                    | caution |  2552 |      40 |         0 |
| `apps/desktop/src/ipc/methods/`                                                 | caution |  2203 |       3 |         0 |
| `apps/desktop/src/updates/`                                                     | caution |  2830 |      29 |         0 |
| `apps/desktop/src/window/`                                                      | caution |  2047 |      10 |         0 |
| `apps/mobile/src/components/`                                                   | keep    |  3999 |       0 |         0 |
| `apps/mobile/src/features/agent-awareness/`                                     | caution |  1585 |      37 |         0 |
| `apps/mobile/src/features/browser/`                                             | keep    |  2724 |       0 |         0 |
| `apps/mobile/src/features/cloud/`                                               | keep    |  1492 |       0 |         0 |
| `apps/mobile/src/features/home/`                                                | keep    |  4552 |       0 |         0 |
| `apps/mobile/src/features/issues/`                                              | keep    |  2553 |       0 |         0 |
| `apps/mobile/src/features/layout/`                                              | keep    |  3022 |       0 |         0 |
| `apps/mobile/src/features/layout/workspace/`                                    | keep    |  3495 |       0 |         0 |
| `apps/mobile/src/features/pull-requests/`                                       | keep    | 12847 |       0 |         0 |
| `apps/mobile/src/features/terminal/`                                            | keep    |  2294 |       0 |         0 |
| `apps/mobile/src/features/voice-input/`                                         | keep    |  1792 |       0 |         0 |
| `apps/mobile/src/native/`                                                       | keep    |  5277 |       0 |         0 |
| `apps/mobile/src/persistence/`                                                  | caution |  1285 |      21 |         1 |
| `apps/mobile/src/widgets/`                                                      | keep    |  1903 |       0 |         0 |
| `apps/server/src/assets/`                                                       | caution |  2018 |       9 |         0 |
| `apps/server/src/cloud/`                                                        | caution |  9441 |     115 |         0 |
| `apps/server/src/git/`                                                          | caution |  5304 |      13 |         0 |
| `apps/server/src/orchestration-v2/testkit/`                                     | caution |  2432 |      16 |         0 |
| `apps/server/src/peer/`                                                         | caution |  3548 |      18 |         0 |
| `apps/server/src/persistence/Migrations/`                                       | caution |  3789 |       1 |         0 |
| `apps/server/src/pullRequest/`                                                  | caution |  6064 |      25 |         0 |
| `apps/server/src/scheduledTasks/`                                               | caution |  3281 |      19 |         0 |
| `apps/server/src/sourceControl/`                                                | caution |  1515 |      11 |         0 |
| `apps/server/src/textGeneration/`                                               | caution |  2362 |       5 |         0 |
| `apps/web/src/browser/`                                                         | keep    |  5362 |       0 |         0 |
| `apps/web/src/components/`                                                      | keep    | 48975 |       0 |         0 |
| `apps/web/src/components/chat/`                                                 | keep    | 68355 |       0 |         0 |
| `apps/web/src/components/files/office/`                                         | keep    |  4554 |       0 |         0 |
| `apps/web/src/components/issue/`                                                | keep    |  3398 |       0 |         0 |
| `apps/web/src/components/preview/`                                              | keep    |  4823 |       0 |         0 |
| `apps/web/src/components/pullRequest/`                                          | keep    | 24427 |       0 |         0 |
| `apps/web/src/components/settings/`                                             | keep    | 69391 |       0 |         0 |
| `apps/web/src/components/sidebar/`                                              | keep    |  7424 |       0 |         0 |
| `apps/web/src/components/ui/`                                                   | keep    |  7155 |       0 |         0 |
| `apps/web/src/components/usage/`                                                | keep    |  4867 |       0 |         0 |
| `apps/web/src/hooks/`                                                           | keep    |  6876 |       0 |         0 |
| `infra/relay/src/agentActivity/`                                                | caution |  4752 |      75 |         0 |
| `infra/relay/src/environments/`                                                 | caution |  5128 |      50 |         0 |
| `packages/client-runtime/src/connection/`                                       | caution |  6112 |      91 |         0 |
| `packages/provider-cursor/src/server/`                                          | caution | 10588 |      52 |         0 |
| `packages/provider-muse/src/server/`                                            | caution |  4409 |      22 |         0 |
| `packages/source-control-bitbucket/src/server/`                                 | caution |  3225 |      32 |         0 |
| `packages/source-control-github/src/server/`                                    | caution | 15593 |     115 |         0 |
| `scripts/scenarios/`                                                            | blocked | 24062 |       0 |         0 |
| `apps/mobile/src/components/ui/`                                                | keep    |  8081 |       0 |         0 |
| `apps/mobile/src/features/connection/`                                          | keep    |  3116 |       0 |         0 |
| `apps/mobile/src/features/projects/`                                            | keep    |  1978 |       0 |         0 |
| `apps/mobile/src/features/settings/`                                            | keep    | 11740 |       0 |         0 |
| `apps/mobile/src/features/settings/components/`                                 | keep    |  1800 |       0 |         0 |
| `apps/mobile/src/features/threads/`                                             | keep    | 39962 |       0 |         0 |
| `apps/mobile/src/features/usage/`                                               | keep    |  2520 |       0 |         0 |
| `apps/server/src/auth/`                                                         | caution |  6426 |     120 |         0 |
| `apps/server/src/persistence/`                                                  | caution |  4409 |      30 |         0 |
| `apps/server/src/ws.ts`                                                         | caution |  4006 |       3 |         0 |
| `apps/web/src/cloud/`                                                           | keep    |  1628 |       0 |         0 |
| `apps/web/src/components/device/`                                               | keep    |  4304 |       0 |         0 |
| `apps/web/src/components/onboarding/`                                           | keep    |  2239 |       0 |         0 |
| `apps/web/src/components/workflows/`                                            | keep    |  4215 |       0 |         0 |
| `apps/web/src/connection/`                                                      | caution |  2296 |      19 |         0 |
| `packages/client-runtime/src/relay/`                                            | caution |  2255 |      30 |         0 |
| `packages/contracts/src/orchestrationV2.ts`                                     | caution |  4431 |      33 |         0 |
| `packages/effect-acp/src/_generated/`                                           | caution | 18953 |       0 |         0 |
| `apps/mobile/src/features/development/`                                         | keep    |   930 |       0 |         8 |
| `oxlint-plugin-t3code/rules/`                                                   | caution |  3639 |       0 |         0 |
| `packages/effect-codex-app-server/src/_generated/`                              | caution | 55446 |       0 |         0 |
| `packages/issue-tracker-linear/schema/`                                         | caution |  3861 |       0 |         2 |

103 of these units have no port on purpose (8 blocked, 95 kept in the original), so 861 units are left to port:

- `apps/web/src/shortcutModifierState.ts`: keep, UI code: keep in the original language
- `apps/marketing/src/components/`: keep, UI code: keep in the original language
- `apps/web/src/commandPaletteStore.ts`: keep, UI code: keep in the original language
- `apps/web/src/panelAnimations.ts`: keep, UI code: keep in the original language
- `apps/web/src/components/permissions/`: keep, UI code: keep in the original language
- `apps/marketing/src/layouts/`: keep, UI code: keep in the original language
- `apps/web/src/AppRoot.tsx`: keep, UI code: keep in the original language
- `apps/web/src/composerHandleContext.ts`: keep, UI code: keep in the original language
- `apps/web/src/useNativeFileDrag.ts`: keep, UI code: keep in the original language
- `apps/marketing/src/pages/`: keep, UI code: keep in the original language
- `apps/marketing/src/pages/[...locale]/`: keep, UI code: keep in the original language
- `apps/web/src/i18n/`: keep, UI code: keep in the original language
- `apps/server/src/bin.ts`: blocked, Uses dynamic code (eval, new Function or computed imports)
- `apps/web/src/pierre-tree-theme.ts`: keep, UI code: keep in the original language
- `apps/web/src/rpc/`: keep, UI code: keep in the original language
- `apps/mobile/modules/t3-source-text/src/SourceText.tsx`: keep, UI code: keep in the original language
- `apps/mobile/src/features/settings/appearance/components/`: keep, UI code: keep in the original language
- `apps/web/src/components/search/`: keep, UI code: keep in the original language
- `infra/task-cache/src/nativeRunHook.js`: blocked, Uses dynamic code (eval, new Function or computed imports)
- `apps/web/src/editorMenuIcons.tsx`: keep, UI code: keep in the original language
- `apps/web/src/sourceControlPresentation.tsx`: keep, UI code: keep in the original language
- `apps/mobile/src/features/observability/`: keep, UI code: keep in the original language
- `apps/web/scripts/`: blocked, `vite` has no Rust equivalent
- `apps/web/src/appInit.tsx`: keep, UI code: keep in the original language
- `apps/web/src/main.tsx`: keep, UI code: keep in the original language
- `apps/web/src/navigationHistory.ts`: keep, UI code: keep in the original language
- `apps/web/src/epubPreviewMain.tsx`: keep, UI code: keep in the original language
- `apps/mobile/src/features/diagnostics/`: keep, UI code: keep in the original language
- `apps/web/src/onboarding/`: keep, UI code: keep in the original language
- `apps/mobile/src/i18n/`: keep, UI code: keep in the original language
- `apps/web/src/components/promptLinks/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/settings/appearance/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/settings/appearance/sections/`: keep, UI code: keep in the original language
- `apps/web/src/components/guest/`: keep, UI code: keep in the original language
- `apps/mobile/src/App.tsx`: keep, UI code: keep in the original language
- `apps/web/src/components/media/`: keep, UI code: keep in the original language
- `apps/mobile/src/Stack.tsx`: keep, UI code: keep in the original language
- `apps/mobile/src/features/pull-requests/guide/`: keep, UI code: keep in the original language
- `apps/web/src/components/clerk/`: keep, UI code: keep in the original language
- `apps/web/src/components/auth/`: keep, UI code: keep in the original language
- `apps/web/src/components/desktop/`: keep, UI code: keep in the original language
- `apps/web/src/components/mcp/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/archive/`: keep, UI code: keep in the original language
- `apps/web/src/routes/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/showcase/`: keep, UI code: keep in the original language
- `apps/web/src/components/cloud/`: keep, UI code: keep in the original language
- `apps/mobile/scripts/`: blocked, Uses dynamic code (eval, new Function or computed imports)
- `apps/mobile/src/features/diffs/`: keep, UI code: keep in the original language
- `apps/web/src/components/pullRequest/guide/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/keyboard/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/devices/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/threads/git/`: keep, UI code: keep in the original language
- `apps/web/src/components/files/`: keep, UI code: keep in the original language
- `apps/mobile/src/lib/`: keep, UI code: keep in the original language
- `scripts/lib/`: blocked, Uses dynamic code (eval, new Function or computed imports)
- `apps/mobile/src/features/review/`: keep, UI code: keep in the original language
- `apps/server/src/speech/`: blocked, Uses dynamic code (eval, new Function or computed imports)
- `apps/web/src/components/diffs/`: keep, UI code: keep in the original language
- `apps/web/src/lib/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/files/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/sharing/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/workflows/`: keep, UI code: keep in the original language
- `apps/mobile/src/state/`: keep, UI code: keep in the original language
- `apps/server/src/workflows/`: blocked, Uses dynamic code (eval, new Function or computed imports)
- `apps/web/src/speech/`: keep, UI code: keep in the original language
- `apps/web/src/state/`: keep, UI code: keep in the original language
- `apps/mobile/src/components/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/browser/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/cloud/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/home/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/issues/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/layout/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/layout/workspace/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/pull-requests/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/terminal/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/voice-input/`: keep, UI code: keep in the original language
- `apps/mobile/src/native/`: keep, UI code: keep in the original language
- `apps/mobile/src/widgets/`: keep, UI code: keep in the original language
- `apps/web/src/browser/`: keep, UI code: keep in the original language
- `apps/web/src/components/`: keep, UI code: keep in the original language
- `apps/web/src/components/chat/`: keep, UI code: keep in the original language
- `apps/web/src/components/files/office/`: keep, UI code: keep in the original language
- `apps/web/src/components/issue/`: keep, UI code: keep in the original language
- `apps/web/src/components/preview/`: keep, UI code: keep in the original language
- `apps/web/src/components/pullRequest/`: keep, UI code: keep in the original language
- `apps/web/src/components/settings/`: keep, UI code: keep in the original language
- `apps/web/src/components/sidebar/`: keep, UI code: keep in the original language
- `apps/web/src/components/ui/`: keep, UI code: keep in the original language
- `apps/web/src/components/usage/`: keep, UI code: keep in the original language
- `apps/web/src/hooks/`: keep, UI code: keep in the original language
- `scripts/scenarios/`: blocked, Uses dynamic code (eval, new Function or computed imports)
- `apps/mobile/src/components/ui/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/connection/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/projects/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/settings/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/settings/components/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/threads/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/usage/`: keep, UI code: keep in the original language
- `apps/web/src/cloud/`: keep, UI code: keep in the original language
- `apps/web/src/components/device/`: keep, UI code: keep in the original language
- `apps/web/src/components/onboarding/`: keep, UI code: keep in the original language
- `apps/web/src/components/workflows/`: keep, UI code: keep in the original language
- `apps/mobile/src/features/development/`: keep, UI code: keep in the original language

Regenerate with `rust-anything map --write`. Commit this file: when the original changes upstream, the next map marks every port whose recording it outdated.
