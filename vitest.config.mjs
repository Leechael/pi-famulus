// Vitest looks for a config upwards from where it starts. This one is found
// from anywhere outside extension/, where a run would skip the hermetic setup
// and tests would write to the real home directory.
throw new Error("Refusing to run: run the tests from extension/ (cd extension && npm test).");
