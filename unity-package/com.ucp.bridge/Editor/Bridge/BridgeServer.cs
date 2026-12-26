using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Net.WebSockets;
using System.Security.Cryptography;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;
using System.Threading.Tasks;
using UnityEditor;
using UnityEngine;

namespace UCP.Bridge
{
    /// <summary>
    /// WebSocket server that runs inside the Unity Editor.
    /// Uses raw TcpListener + manual WebSocket upgrade for maximum compatibility.
    /// Starts automatically via [InitializeOnLoad] and handles JSON-RPC commands.
    /// </summary>
    [InitializeOnLoad]
    public static class BridgeServer
    {
        private const int DefaultPort = 21342;
        private const int MaxPort = 21352;
        private const int MaxConnections = 4;
        private const string ProtocolVersion = "0.7.1";

        private static TcpListener s_listener;
        private static CancellationTokenSource s_cts;
        private static readonly List<WebSocket> s_clients = new();
        private static readonly object s_clientLock = new();
        private static int s_port;
        private static string s_token;
        private static bool s_running;

        // Handshake payload, captured once on the main thread at startup. `Application.dataPath`
        // and friends are main-thread-only, which is the sole reason the handshake used to be
        // queued behind `EditorApplication.update` -- see the socket-thread fast path in Dispatch.
        private static string s_unityVersion = string.Empty;
        private static string s_projectName = string.Empty;
        private static string s_projectPath = string.Empty;

        // Main-thread action queue
        private static readonly ConcurrentQueue<Action> s_mainThreadQueue = new();
        // UTC ticks of the last EditorApplication.update we saw. Written by the main thread,
        // read by the socket thread in the handshake so a client can tell "the editor's main
        // thread is stalled" (modal dialog, synchronous import, domain reload) apart from "busy".
        private static long s_lastMainThreadTick;
        // EditorApplication.isCompiling as of the last pump, so the off-thread handshake can warn
        // a client that a domain reload is imminent instead of letting its request race it.
        private static int s_compiling;
        // Set by `compile` / `refresh-assets` when they ask Unity for a recompile. Unity starts
        // that compile on a later update, so for a few frames EditorApplication.isCompiling is
        // still false; a request accepted in that window (notably `play`) is discarded by the
        // reload that follows. Treat the request as "compiling" until Unity picks it up, with a
        // bounded grace so a request that produced no compile cannot wedge the flag.
        private static long s_compileRequestedTicks;
        private const long CompileRequestGraceTicks = TimeSpan.TicksPerSecond * 10;
        // Unity picks a requested compile up within a few updates. Once the editor has pumped this
        // many updates over at least this long, neither compiling nor importing, the request found
        // nothing to compile; holding the flag for the full grace stalled the next command by 10 s.
        // Both conditions are needed: updates alone pass in milliseconds on a fast loop, and time
        // alone passes during a single blocking operation.
        private const int CompileRequestIdlePumps = 10;
        private const long CompileRequestIdleTicks = TimeSpan.TicksPerSecond;
        // Main thread only.
        private static int s_idlePumpsSinceRequest;
        private static long s_firstIdlePumpTicks;

        internal static void NoteCompileRequested()
        {
            s_idlePumpsSinceRequest = 0;
            s_firstIdlePumpTicks = 0;
            System.Threading.Volatile.Write(ref s_compileRequestedTicks, DateTime.UtcNow.Ticks);
            System.Threading.Volatile.Write(ref s_compiling, 1);
        }

        internal static void ClearCompileRequestForTests()
        {
            System.Threading.Volatile.Write(ref s_compileRequestedTicks, 0);
            System.Threading.Volatile.Write(ref s_compiling, EditorApplication.isCompiling ? 1 : 0);
        }

        /// <summary>Unity is compiling, updating the asset database, or about to compile on request.</summary>
        internal static bool IsCompilePending
        {
            get
            {
                if (EditorApplication.isCompiling || EditorApplication.isUpdating)
                    return true;
                var requested = System.Threading.Volatile.Read(ref s_compileRequestedTicks);
                return requested != 0 && DateTime.UtcNow.Ticks - requested < CompileRequestGraceTicks;
            }
        }

        /// <summary>Whether a requested compile that Unity has not started is still expected to start.</summary>
        internal static bool CompileRequestStillPending(long now, long requested, int idlePumps, long firstIdlePump)
        {
            if (now - requested >= CompileRequestGraceTicks)
                return false;
            return idlePumps < CompileRequestIdlePumps || now - firstIdlePump < CompileRequestIdleTicks;
        }

        private static bool SampleCompiling()
        {
            if (EditorApplication.isCompiling)
            {
                // The real compile has started; from here the live flag is authoritative.
                System.Threading.Volatile.Write(ref s_compileRequestedTicks, 0);
                return true;
            }
            if (EditorApplication.isUpdating)
            {
                s_idlePumpsSinceRequest = 0;
                return true;
            }
            var requested = System.Threading.Volatile.Read(ref s_compileRequestedTicks);
            if (requested == 0)
                return false;
            var now = DateTime.UtcNow.Ticks;
            if (s_idlePumpsSinceRequest++ == 0)
                s_firstIdlePumpTicks = now;
            if (CompileRequestStillPending(now, requested, s_idlePumpsSinceRequest, s_firstIdlePumpTicks))
                return true;
            System.Threading.Volatile.Write(ref s_compileRequestedTicks, 0);
            return false;
        }
        private static bool s_summaryFailureLogged;

        // Command router
        private static readonly CommandRouter s_router = new();

        // Log subscribers
        private static readonly HashSet<WebSocket> s_logSubscribers = new();

        static BridgeServer()
        {
            // Use delayCall + update fallback to ensure reliable startup after domain reload
            EditorApplication.delayCall += Initialize;
            EditorApplication.update += EnsureRunning;
        }

        private static void EnsureRunning()
        {
            if (!s_running)
            {
                EditorApplication.update -= EnsureRunning;
                Initialize();
            }
            else
            {
                EditorApplication.update -= EnsureRunning;
            }
        }

        private static void Initialize()
        {
            if (s_running) return;

            try
            {
                CaptureEditorIdentity();
                RegisterHandlers();
                LogsController.SeedHistoryFromConsole();

                EditorApplication.update += PumpMainThread;
                EditorApplication.quitting += Shutdown;
                AssemblyReloadEvents.beforeAssemblyReload += Shutdown;
                Application.logMessageReceivedThreaded += OnLogMessage;

                s_token = Guid.NewGuid().ToString("N").Substring(0, 16);
                StartServer();
            }
            catch (Exception ex)
            {
                Debug.LogError($"[UCP] Failed to initialize bridge: {ex}");
            }
        }

        /// <summary>
        /// Read the editor/project identity once, on the main thread, so the handshake handler is
        /// pure and can run anywhere.
        /// </summary>
        private static void CaptureEditorIdentity()
        {
            s_unityVersion = Application.unityVersion;
            s_projectName = Application.productName;
            s_projectPath = Path.GetDirectoryName(Application.dataPath);
        }

        private static void RegisterHandlers()
        {
            // Handshake
            s_router.Register("handshake", (paramsJson) =>
            {
                // Touches no Unity API -- see CaptureEditorIdentity. Keep it that way: the
                // socket-thread fast path in Dispatch depends on it.
                return new
                {
                    serverVersion = ProtocolVersion,
                    protocolVersion = ProtocolVersion,
                    unityVersion = s_unityVersion,
                    projectName = s_projectName,
                    projectPath = s_projectPath,
                    mainThreadTickAgeMs = MainThreadTickAgeMs(),
                    compiling = System.Threading.Volatile.Read(ref s_compiling) == 1
                };
            });

            // Play mode
            PlayModeController.Register(s_router);

            // Compilation
            CompilationController.Register(s_router);

            // Editor lifecycle
            EditorController.Register(s_router);

            // Scenes
            SceneController.Register(s_router);

            // Snapshots
            SnapshotController.Register(s_router);

            // Screenshots
            ScreenshotController.Register(s_router);

            // Lightweight video recording
            RecordingController.Register(s_router);

            // UI Toolkit authoring, inspection, linting, and capture
            UiController.Register(s_router);

            // Logs
            LogsController.Register(s_router);

            // Tests
            TestRunnerController.Register(s_router);

            // Profiler
            ProfilerController.Register(s_router);

            // Scripts (exec)
            ScriptController.Register(s_router);

            // Files
            FileController.Register(s_router);

            // Version Control (Unity VCS / Plastic SCM)
            VcsController.Register(s_router);

            // Object Properties
            PropertyController.Register(s_router);

            // Hierarchy Operations
            HierarchyController.Register(s_router);

            // Transform authoring (move/rotate/scale/look-at, bulk read)
            TransformController.Register(s_router);

            // Spatial queries (raycast/overlap/bounds/ground/nearest)
            SpatialController.Register(s_router);

            // Composed visual perception (capture/isolate/orbit)
            ViewController.Register(s_router);

            // Asset Management
            AssetController.Register(s_router);
            ImporterController.Register(s_router);

            // Editor Settings (Player, Quality, Physics, Lighting, Tags/Layers)
            EditorSettingsController.Register(s_router);

            // Material Properties
            MaterialController.Register(s_router);

            // Prefab Operations
            PrefabController.Register(s_router);

            // Build Pipeline
            BuildController.Register(s_router);

            // Package management
            PackagesController.Register(s_router);

            // Reference search (bridge fallback)
            ReferenceController.Register(s_router);

            // Shader diagnostics
            ShaderController.Register(s_router);

            // Hot reload (method-body patches without a domain reload)
            HotReloadController.Register(s_router);
        }

        private static void StartServer()
        {
            s_cts = new CancellationTokenSource();

            for (int port = DefaultPort; port <= MaxPort; port++)
            {
                try
                {
                    s_listener = new TcpListener(IPAddress.Loopback, port);
                    s_listener.Start();
                    s_port = port;
                    s_running = true;
                    Debug.Log($"[UCP] Bridge server started on port {port}");
                    break;
                }
                catch (Exception)
                {
                    s_listener?.Stop();
                    s_listener = null;
                }
            }

            if (!s_running)
            {
                Debug.LogError("[UCP] Failed to start bridge server - all ports in use");
                return;
            }

            WriteLockFile();
            Task.Run(() => AcceptLoop(s_cts.Token));
        }

        private static async Task AcceptLoop(CancellationToken ct)
        {
            while (!ct.IsCancellationRequested && s_running)
            {
                try
                {
                    var tcp = await s_listener.AcceptTcpClientAsync();
                    var stream = tcp.GetStream();

                    // Read HTTP upgrade request (may arrive in multiple segments)
                    var requestBuilder = new StringBuilder();
                    var buffer = new byte[4096];
                    do
                    {
                        int read = await stream.ReadAsync(buffer, 0, buffer.Length, ct);
                        if (read == 0) { tcp.Close(); continue; }
                        requestBuilder.Append(Encoding.UTF8.GetString(buffer, 0, read));
                    }
                    while (!requestBuilder.ToString().Contains("\r\n\r\n") && stream.DataAvailable);

                    var request = requestBuilder.ToString();

                    // Check if it's a WebSocket upgrade
                    if (!request.Contains("Upgrade: websocket", StringComparison.OrdinalIgnoreCase))
                    {
                        var resp = "HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\n\r\n";
                        var respBytes = Encoding.UTF8.GetBytes(resp);
                        await stream.WriteAsync(respBytes, 0, respBytes.Length, ct);
                        tcp.Close();
                        continue;
                    }

                    // Extract Sec-WebSocket-Key
                    var keyMatch = Regex.Match(request, @"Sec-WebSocket-Key:\s*(\S+)",
                        RegexOptions.IgnoreCase);
                    if (!keyMatch.Success)
                    {
                        Debug.LogError("[UCP] No Sec-WebSocket-Key found in request");
                        tcp.Close();
                        continue;
                    }

                    var wsKey = keyMatch.Groups[1].Value.Trim();
                    var acceptKey = ComputeWebSocketAcceptKey(wsKey);

                    // Send upgrade response
                    var upgradeResponse =
                        "HTTP/1.1 101 Switching Protocols\r\n" +
                        "Upgrade: websocket\r\n" +
                        "Connection: Upgrade\r\n" +
                        $"Sec-WebSocket-Accept: {acceptKey}\r\n\r\n";
                    var upgradeBytes = Encoding.UTF8.GetBytes(upgradeResponse);
                    await stream.WriteAsync(upgradeBytes, 0, upgradeBytes.Length, ct);

                    // Create WebSocket from stream
                    var ws = WebSocket.CreateFromStream(stream, true, null, TimeSpan.FromSeconds(30));

                    lock (s_clientLock)
                    {
                        if (s_clients.Count >= MaxConnections)
                        {
                            _ = ws.CloseAsync(WebSocketCloseStatus.PolicyViolation,
                                "Max connections reached", CancellationToken.None);
                            continue;
                        }
                        s_clients.Add(ws);
                    }

                    _ = Task.Run(() => HandleClient(ws, ct));
                }
                catch (ObjectDisposedException) { break; }
                catch (SocketException) { break; }
                catch (Exception ex)
                {
                    if (!ct.IsCancellationRequested)
                        Debug.LogError($"[UCP] Accept error: {ex.Message}");
                }
            }
        }

        private static string ComputeWebSocketAcceptKey(string key)
        {
            const string magic = "258EAFA5-E914-47DA-95CA-5AB5DC85B11B";
            var combined = key + magic;
            var hash = SHA1.Create().ComputeHash(Encoding.UTF8.GetBytes(combined));
            return Convert.ToBase64String(hash);
        }

        private static async Task HandleClient(WebSocket ws, CancellationToken ct)
        {
            var buffer = new byte[64 * 1024]; // 64KB buffer

            try
            {
                while (ws.State == WebSocketState.Open && !ct.IsCancellationRequested)
                {
                    var segment = new ArraySegment<byte>(buffer);
                    WebSocketReceiveResult received;
                    var messageBuilder = new StringBuilder();

                    do
                    {
                        received = await ws.ReceiveAsync(segment, ct);
                        if (received.MessageType == WebSocketMessageType.Close)
                        {
                            await ws.CloseAsync(WebSocketCloseStatus.NormalClosure, "", CancellationToken.None);
                            return;
                        }
                        messageBuilder.Append(Encoding.UTF8.GetString(buffer, 0, received.Count));
                    }
                    while (!received.EndOfMessage);

                    var message = messageBuilder.ToString();
                    ProcessMessage(ws, message);
                }
            }
            catch (OperationCanceledException) { }
            catch (WebSocketException) { }
            catch (Exception ex)
            {
                Debug.LogError($"[UCP] Client error: {ex.Message}");
            }
            finally
            {
                lock (s_clientLock)
                {
                    s_clients.Remove(ws);
                    s_logSubscribers.Remove(ws);
                }
            }
        }

        private static void ProcessMessage(WebSocket ws, string message)
        {
            // Parse JSON-RPC request
            long id = 0;
            string method = null;
            string paramsJson = "{}";

            try
            {
                // Minimal JSON parsing using Unity's JsonUtility won't work well for dynamic JSON.
                // Use a simple manual parse for the top-level fields.
                var json = MiniJson.Deserialize(message) as Dictionary<string, object>;
                if (json == null)
                {
                    SendError(ws, 0, ErrorCodes.ParseError, "Invalid JSON");
                    return;
                }

                if (json.TryGetValue("id", out var idVal))
                    id = Convert.ToInt64(idVal);

                if (json.TryGetValue("method", out var methodVal))
                    method = methodVal as string;

                if (json.TryGetValue("params", out var paramsVal))
                    paramsJson = MiniJson.Serialize(paramsVal);
            }
            catch (Exception ex)
            {
                SendError(ws, 0, ErrorCodes.ParseError, $"Parse error: {ex.Message}");
                return;
            }

            if (string.IsNullOrEmpty(method))
            {
                SendError(ws, id, ErrorCodes.InvalidRequest, "Missing 'method' field");
                return;
            }

            // Handle log subscription specially
            if (method == "logs/subscribe")
            {
                lock (s_clientLock) { s_logSubscribers.Add(ws); }
            }
            else if (method == "logs/unsubscribe")
            {
                lock (s_clientLock) { s_logSubscribers.Remove(ws); }
            }

            var capturedId = id;
            var capturedMethod = method;
            var capturedParams = paramsJson;
            var capturedWs = ws;

            // Answer the handshake straight off the socket thread. Everything it returns is
            // cached, so queueing it only bought a wait for the next `EditorApplication.update`
            // tick -- roughly 90 ms on an idle editor, paid by *every* CLI command before its
            // real request could even be dispatched.
            if (capturedMethod == "handshake")
            {
                SendResponse(capturedWs, s_router.Dispatch(capturedMethod, capturedId, capturedParams));
                return;
            }

            // Dispatch on main thread
            s_mainThreadQueue.Enqueue(() =>
            {
                var logCursor = LogsController.GetLatestId();
                var response = s_router.Dispatch(capturedMethod, capturedId, capturedParams);
                SendResponse(capturedWs, response, logCursor);
            });
        }

        /// <summary>Milliseconds since the main thread last pumped; -1 before the first pump.</summary>
        internal static long MainThreadTickAgeMs()
        {
            var last = System.Threading.Volatile.Read(ref s_lastMainThreadTick);
            if (last == 0) return -1;
            return (DateTime.UtcNow.Ticks - last) / TimeSpan.TicksPerMillisecond;
        }

        private static void SendResponse(WebSocket ws, JsonRpcResponse response, long? logCursor = null)
        {
            try
            {
                var json = MiniJson.Serialize(ResponseToDict(response, logCursor));
                var bytes = Encoding.UTF8.GetBytes(json);
                _ = ws.SendAsync(new ArraySegment<byte>(bytes),
                    WebSocketMessageType.Text, true, CancellationToken.None);
            }
            catch (Exception ex)
            {
                Debug.LogError($"[UCP] Send error: {ex.Message}");
            }
        }

        private static void SendError(WebSocket ws, long id, int code, string message)
        {
            SendResponse(ws, JsonRpcResponse.Error(id, code, message));
        }

        /// <summary>
        /// Send a notification to log subscribers only.
        /// </summary>
        public static void SendNotification(string method, object data)
        {
            SendNotificationTo(method, data, false);
        }

        /// <summary>
        /// Broadcast a notification to ALL connected clients.
        /// Use for test results and other non-log notifications.
        /// </summary>
        public static void BroadcastNotification(string method, object data)
        {
            SendNotificationTo(method, data, true);
        }

        private static void SendNotificationTo(string method, object data, bool toAll)
        {
            var dict = new Dictionary<string, object>
            {
                ["jsonrpc"] = "2.0",
                ["method"] = method,
                ["params"] = data
            };
            var json = MiniJson.Serialize(dict);
            var bytes = Encoding.UTF8.GetBytes(json);
            var segment = new ArraySegment<byte>(bytes);

            List<WebSocket> targets;
            lock (s_clientLock)
            {
                targets = toAll
                    ? new List<WebSocket>(s_clients)
                    : new List<WebSocket>(s_logSubscribers);
            }

            foreach (var ws in targets)
            {
                try
                {
                    if (ws.State == WebSocketState.Open)
                    {
                        _ = ws.SendAsync(segment, WebSocketMessageType.Text, true, CancellationToken.None);
                    }
                }
                catch { /* ignore send failures for notifications */ }
            }
        }

        private static void OnLogMessage(string message, string stackTrace, LogType type)
        {
            RecordingController.NotifyLog(message);
            // Don't forward our own log messages to avoid infinite recursion
            if (message.StartsWith("[UCP]")) return;

            SendNotification("log", LogsController.RecordLog(message, stackTrace, type));
        }

        private static void PumpMainThread()
        {
            System.Threading.Volatile.Write(ref s_lastMainThreadTick, DateTime.UtcNow.Ticks);
            var compiling = SampleCompiling();
            System.Threading.Volatile.Write(ref s_compiling, compiling ? 1 : 0);
            // An unfocused editor throttles its loop (Preferences > Interaction Mode). Queueing a
            // player-loop update while work is pending keeps compiles, imports, and reloads moving
            // without the CLI having to drag the window to the foreground.
            if (compiling || EditorApplication.isUpdating || !s_mainThreadQueue.IsEmpty)
                EditorApplication.QueuePlayerLoopUpdate();
            int processed = 0;
            while (s_mainThreadQueue.TryDequeue(out var action) && processed < 50)
            {
                try { action(); }
                catch (Exception ex) { Debug.LogError($"[UCP] Main thread error: {ex}"); }
                processed++;
            }
        }

        private static void WriteLockFile()
        {
            try
            {
                var projectPath = Path.GetDirectoryName(Application.dataPath);
                var ucpDir = Path.Combine(projectPath, ".ucp");
                Directory.CreateDirectory(ucpDir);

                var lockData = new Dictionary<string, object>
                {
                    ["pid"] = System.Diagnostics.Process.GetCurrentProcess().Id,
                    ["port"] = s_port,
                    ["protocolVersion"] = ProtocolVersion,
                    ["unityVersion"] = Application.unityVersion,
                    ["projectPath"] = projectPath,
                    ["startedAt"] = DateTime.UtcNow.ToString("o"),
                    ["token"] = s_token
                };

                File.WriteAllText(
                    Path.Combine(ucpDir, "bridge.lock"),
                    MiniJson.Serialize(lockData)
                );
            }
            catch (Exception ex)
            {
                Debug.LogError($"[UCP] Failed to write lock file: {ex.Message}");
            }
        }

        private static void CleanLockFile()
        {
            try
            {
                var projectPath = Path.GetDirectoryName(Application.dataPath);
                var lockPath = Path.Combine(projectPath, ".ucp", "bridge.lock");
                if (File.Exists(lockPath))
                    File.Delete(lockPath);
            }
            catch { }
        }

        private static void Shutdown()
        {
#if UNITY_6000_0_OR_NEWER
            UiOperationManager.Shutdown();
#endif
            if (!s_running) return;
            s_running = false;

            Debug.Log("[UCP] Bridge server shutting down");

            RecordingController.Shutdown();

            s_cts?.Cancel();

            // Stop listener first to release port immediately
            try { s_listener?.Stop(); }
            catch { }
            s_listener = null;

            lock (s_clientLock)
            {
                foreach (var ws in s_clients)
                {
                    try { ws.CloseAsync(WebSocketCloseStatus.NormalClosure, "Shutting down", CancellationToken.None); }
                    catch { }
                }
                s_clients.Clear();
                s_logSubscribers.Clear();
            }

            s_cts?.Dispose();
            s_cts = null;

            CleanLockFile();

            EditorApplication.update -= PumpMainThread;
            Application.logMessageReceivedThreaded -= OnLogMessage;
        }

        /// <param name="logCursor">
        /// Present for responses produced on the main thread: the log id captured before dispatch.
        /// The editor-state summary is attached as a sibling of result/error, and only then --
        /// the handshake is answered off-thread where none of the editor APIs may be touched.
        /// </param>
        internal static Dictionary<string, object> ResponseToDict(JsonRpcResponse r, long? logCursor = null)
        {
            var dict = new Dictionary<string, object>
            {
                ["jsonrpc"] = "2.0",
                ["id"] = r.id
            };

            if (logCursor.HasValue)
            {
                try
                {
                    dict["editor"] = EditorStateSummary.Capture(logCursor.Value);
                }
                catch (Exception ex)
                {
                    // Never let awareness break a response; note the failure once per domain.
                    if (!s_summaryFailureLogged)
                    {
                        s_summaryFailureLogged = true;
                        Debug.LogWarning($"[UCP] editor state summary unavailable: {ex.Message}");
                    }
                }
            }

            if (r.error != null)
            {
                dict["error"] = new Dictionary<string, object>
                {
                    ["code"] = r.error.code,
                    ["message"] = r.error.message,
                    ["data"] = r.error.data
                };
            }
            else
            {
                dict["result"] = r.result;
            }

            return dict;
        }
    }
}
