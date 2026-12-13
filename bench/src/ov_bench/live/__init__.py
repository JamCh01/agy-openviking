"""Live runs: the plugins under test inside the real agy, driven through stream-json sessions.

Unlike the replay suites, a live run starts the agy CLI and so uses the signed-in agy account for
real model requests. agy accounts have been disabled after scripted runs, so `ov-bench live`
refuses to start without `--accept-account-risk`, stops at the first quota or permission error and
never retries. See `host` for what it changes in agy's configuration and how that is put back.
"""
