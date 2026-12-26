using NUnit.Framework;
using UnityEditor;

namespace UCP.Bridge.Tests
{
    /// <summary>
    /// A requested compile counts as compiling before Unity starts it. Without this, a `play`
    /// request that lands in the frames between `compile --no-wait` and the actual compile is
    /// discarded by the reload that follows (Unity 6000.6 stays in edit mode).
    /// </summary>
    public sealed class CompilePendingTests
    {
        [Test]
        public void RequestedCompile_CountsAsPendingUntilUnityPicksItUp()
        {
            if (EditorApplication.isCompiling || EditorApplication.isUpdating)
                Assert.Ignore("the editor is already compiling; the flag would be true regardless");

            Assert.That(BridgeServer.IsCompilePending, Is.False, "nothing was requested yet");
            BridgeServer.NoteCompileRequested();
            Assert.That(BridgeServer.IsCompilePending, Is.True, "a fresh request must read as pending");
            BridgeServer.ClearCompileRequestForTests();
            Assert.That(BridgeServer.IsCompilePending, Is.False);
        }

        [Test]
        public void RequestThatProducedNoCompile_StopsPendingOnceTheEditorHasIdled()
        {
            const long second = System.TimeSpan.TicksPerSecond;
            const long requested = 100 * second;

            Assert.That(BridgeServer.CompileRequestStillPending(requested + second / 10, requested, 50, requested),
                Is.True, "many updates in 100 ms are not evidence that no compile is coming");
            Assert.That(BridgeServer.CompileRequestStillPending(requested + 5 * second, requested, 2, requested),
                Is.True, "two updates around a blocking operation are not evidence either");
            Assert.That(BridgeServer.CompileRequestStillPending(requested + 5 * second, requested, 50, requested + 9 * second / 2),
                Is.True, "idle time counts from the first idle update, not from the request");
            Assert.That(BridgeServer.CompileRequestStillPending(requested + 2 * second, requested, 10, requested),
                Is.False, "an editor that idled this long has nothing to compile");
            Assert.That(BridgeServer.CompileRequestStillPending(requested + 10 * second, requested, 0, 0),
                Is.False, "the hard grace still bounds the flag");
        }
    }
}
