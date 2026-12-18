-- Rex's configuration in the yard-fixture image (REX_CONFIG): test only.
--
-- The scripted agent tells Rex how to resume it (`scripted --resume TASK`) once a case asks it
-- to survive a restart. Rex resumes a program only by a rule; this is scripted's, for its
-- tasks' directories (~/work, and each task's worktree under it).
rex.set("resume.trust.scripted", {
  command = { "scripted", "--resume", rex.match.name },
  dir = "~/work",
})
