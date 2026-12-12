// Probes in the style of QUIC-Attacker (USENIX Security 2026), written against
// TLS-Attacker 7.8.0's QUIC stack from the paper's description of its three
// families: P (a payload split over frames), F (a frame type the packet type
// forbids) and S (stream frames in conflicting orders). The paper's own suite
// is a separate artifact; this file is not it.
//
// Usage: java -cp "lib/*:." Probes <host> <port> [filter]
// One line per probe on stdout, tab separated.

import de.rub.nds.tlsattacker.core.config.Config;
import de.rub.nds.tlsattacker.core.config.delegate.QuicDelegate;
import de.rub.nds.tlsattacker.core.connection.OutboundConnection;
import de.rub.nds.tlsattacker.core.constants.RunningModeType;
import de.rub.nds.tlsattacker.core.protocol.message.extension.sni.ServerNamePair;
import de.rub.nds.tlsattacker.core.quic.frame.*;
import de.rub.nds.tlsattacker.core.state.State;
import de.rub.nds.tlsattacker.core.workflow.WorkflowExecutor;
import de.rub.nds.tlsattacker.core.workflow.WorkflowTrace;
import de.rub.nds.tlsattacker.core.workflow.action.*;
import de.rub.nds.tlsattacker.core.workflow.action.executor.ActionOption;
import de.rub.nds.tlsattacker.core.workflow.action.executor.WorkflowExecutorType;
import de.rub.nds.tlsattacker.core.workflow.factory.WorkflowConfigurationFactory;
import de.rub.nds.tlsattacker.core.workflow.WorkflowExecutorFactory;
import de.rub.nds.tlsattacker.core.workflow.factory.WorkflowTraceType;
import java.nio.charset.StandardCharsets;
import java.util.*;
import java.util.function.Supplier;

public class Probes {
    static String host;
    static int port;

    // HTTP/3: the client's control stream (type 0, an empty SETTINGS frame) and
    // GET / as one HEADERS frame of static QPACK entries.
    static final byte[] CONTROL = {0x00, 0x04, 0x00};
    static final byte[] GET = get();

    static byte[] get() {
        byte[] name = "localhost".getBytes(StandardCharsets.US_ASCII);
        byte[] out = new byte[2 + 2 + 3 + 2 + name.length];
        int i = 0;
        out[i++] = 0x01; // HEADERS
        out[i++] = (byte) (out.length - 2);
        out[i++] = 0x00; // required insert count
        out[i++] = 0x00; // base
        out[i++] = (byte) 0xD1; // :method GET
        out[i++] = (byte) 0xD7; // :scheme https
        out[i++] = (byte) 0xC1; // :path /
        out[i++] = 0x50; // :authority, literal value
        out[i++] = (byte) name.length;
        System.arraycopy(name, 0, out, i, name.length);
        return out;
    }

    enum Mode {
        SAME_PACKET, // every frame of a flight in one packet
        COALESCED, // one packet per frame, one datagram
        DATAGRAMS // one packet per frame, one datagram per packet
    }

    static Config config(Mode mode) {
        Config config = new Config();
        config.setDefaultRunningMode(RunningModeType.CLIENT);
        OutboundConnection con = config.getDefaultClientConnection();
        con.setHostname(host);
        con.setIp("127.0.0.1");
        con.setPort(port);
        config.setDefaultSniHostnames(
                new LinkedList<>(
                        List.of(
                                new ServerNamePair(
                                        config.getSniType().getValue(),
                                        host.getBytes(StandardCharsets.US_ASCII)))));
        QuicDelegate quic = new QuicDelegate(true);
        quic.applyDelegate(config);
        con.setTimeout(500);
        config.setAddAlpnExtension(true);
        config.setDefaultProposedAlpnProtocols("h3");
        config.setQuicFrameLayerAllConfigurationsOnePacket(mode != Mode.DATAGRAMS);
        config.setQuicPacketLayerAllConfigurationsOnePacket(mode == Mode.SAME_PACKET);
        return config;
    }

    static class Outcome {
        boolean handshakeDone;
        boolean response; // stream data from the server on a request stream
        Long close; // error code of a CONNECTION_CLOSE
        String reason = "";
        boolean reset; // RESET_STREAM or STOP_SENDING from the server
        String error = "";

        String closeName() {
            if (close == null) return "-";
            String[] names = {
                "NO_ERROR", "INTERNAL_ERROR", "CONNECTION_REFUSED", "FLOW_CONTROL_ERROR",
                "STREAM_LIMIT_ERROR", "STREAM_STATE_ERROR", "FINAL_SIZE_ERROR",
                "FRAME_ENCODING_ERROR", "TRANSPORT_PARAMETER_ERROR",
                "CONNECTION_ID_LIMIT_ERROR", "PROTOCOL_VIOLATION", "INVALID_TOKEN",
                "APPLICATION_ERROR", "CRYPTO_BUFFER_EXCEEDED", "KEY_UPDATE_ERROR",
                "AEAD_LIMIT_REACHED", "NO_VIABLE_PATH"
            };
            if (close >= 0 && close < names.length) return names[(int) (long) close];
            return "0x" + Long.toHexString(close);
        }
    }

    interface Shape {
        void shape(Config config, WorkflowTrace trace, List<TlsAction> base);
    }

    static Outcome run(Mode mode, Shape shape) {
        Config config = config(mode);
        WorkflowTrace trace =
                new WorkflowConfigurationFactory(config)
                        .createWorkflowTrace(WorkflowTraceType.HANDSHAKE, RunningModeType.CLIENT);
        List<TlsAction> base = new ArrayList<>(trace.getTlsActions());
        // Nothing is sent twice: a receive that does not find what it waits
        // for may fail, and the flight before it is not retransmitted.
        config.setMaxUDPRetransmissions(0);
        base.get(3).addActionOption(ActionOption.MAY_FAIL);
        if (shape != null) shape.shape(config, trace, base);
        for (int i = 0; i < 2; i++) {
            ReceiveQuicTillAction wait =
                    new ReceiveQuicTillAction(new ConnectionCloseFrame(true));
            wait.addActionOption(ActionOption.MAY_FAIL);
            trace.addTlsAction(wait);
        }
        Outcome out = new Outcome();
        State state = new State(config, trace);
        try {
            WorkflowExecutor executor =
                    WorkflowExecutorFactory.createWorkflowExecutor(WorkflowExecutorType.QUIC, state);
            executor.executeWorkflow();
        } catch (Exception e) {
            out.error = e.getClass().getSimpleName();
        }
        for (TlsAction action : trace.getTlsActions()) {
            if (!(action instanceof CommonReceiveAction)) continue;
            List<QuicFrame> frames = ((CommonReceiveAction) action).getReceivedQuicFrames();
            if (frames == null) continue;
            for (QuicFrame frame : frames) {
                if (frame instanceof HandshakeDoneFrame) out.handshakeDone = true;
                if (frame instanceof ResetStreamFrame || frame instanceof StopSendingFrame)
                    out.reset = true;
                if (frame instanceof StreamFrame) {
                    StreamFrame s = (StreamFrame) frame;
                    if (s.getStreamId() != null && s.getStreamId().getValue() % 4 == 0)
                        out.response = true;
                }
                if (frame instanceof ConnectionCloseFrame) {
                    ConnectionCloseFrame c = (ConnectionCloseFrame) frame;
                    if (c.getErrorCode() != null) out.close = c.getErrorCode().getValue();
                    if (c.getReasonPhrase() != null && c.getReasonPhrase().getValue() != null)
                        out.reason =
                                new String(c.getReasonPhrase().getValue(), StandardCharsets.UTF_8);
                }
            }
        }
        try {
            ConnectionCloseFrame c =
                    state.getContext().getQuicContext().getReceivedConnectionCloseFrame();
            if (c != null && out.close == null && c.getErrorCode() != null) {
                out.close = c.getErrorCode().getValue();
                if (c.getReasonPhrase() != null && c.getReasonPhrase().getValue() != null)
                    out.reason = new String(c.getReasonPhrase().getValue(), StandardCharsets.UTF_8);
            }
        } catch (Exception e) {
            // no context
        }
        try {
            state.getContext().getTransportHandler().closeConnection();
        } catch (Exception e) {
            // already closed
        }
        return out;
    }

    static SendAction request(int stream) {
        return new SendAction(new StreamFrame(GET, stream, 0, true));
    }

    static SendAction control() {
        return new SendAction(new StreamFrame(CONTROL, 2, 0, false));
    }

    /** A plain handshake and GET: does the server still answer? */
    static boolean alive() {
        Outcome out =
                run(
                        Mode.SAME_PACKET,
                        (config, trace, base) -> {
                            trace.addTlsAction(control());
                            trace.addTlsAction(request(0));
                        });
        return out.response;
    }

    static String filter = "";

    static void probe(String id, String what, String expect, Mode mode, Shape shape) {
        if (!id.startsWith(filter) && !id.contains(filter)) return;
        Outcome out = run(mode, shape);
        boolean alive = alive();
        System.out.println(
                String.join(
                        "\t",
                        id,
                        what,
                        mode.name().toLowerCase(),
                        "expect=" + expect,
                        "handshake_done=" + out.handshakeDone,
                        "response=" + out.response,
                        "reset=" + out.reset,
                        "close=" + out.closeName(),
                        "reason=" + out.reason.replace('\t', ' '),
                        "tool_error=" + out.error,
                        "alive_after=" + alive));
        System.out.flush();
    }

    static Map<String, Supplier<QuicFrame>> forbiddenBeforeOneRtt() {
        Map<String, Supplier<QuicFrame>> frames = new LinkedHashMap<>();
        frames.put("STREAM", () -> new StreamFrame(GET, 0, 0, true));
        frames.put("RESET_STREAM", () -> new ResetStreamFrame(0, 0, 0));
        frames.put("STOP_SENDING", () -> new StopSendingFrame(0, 0));
        frames.put("NEW_TOKEN", NewTokenFrame::new);
        frames.put("MAX_DATA", () -> new MaxDataFrame(1 << 20));
        frames.put("MAX_STREAM_DATA", () -> new MaxStreamDataFrame(0, 1 << 20));
        frames.put("MAX_STREAMS", () -> new MaxStreamsFrame(true, 100));
        frames.put("DATA_BLOCKED", () -> new DataBlockedFrame(1 << 20));
        frames.put("STREAM_DATA_BLOCKED", () -> new StreamDataBlockedFrame(0, 1 << 20));
        frames.put("STREAMS_BLOCKED", () -> new StreamsBlockedFrame(true, 100));
        frames.put("RETIRE_CONNECTION_ID", () -> new RetireConnectionIdFrame(0));
        frames.put("PATH_CHALLENGE", PathChallengeFrame::new);
        frames.put("PATH_RESPONSE", PathResponseFrame::new);
        frames.put("HANDSHAKE_DONE", HandshakeDoneFrame::new);
        return frames;
    }

    static List<QuicFrame> list(QuicFrame... frames) {
        return new ArrayList<>(Arrays.asList(frames));
    }

    public static void main(String[] args) {
        host = args[0];
        port = Integer.parseInt(args[1]);
        if (args.length > 2) filter = args[2];

        probe("B0", "plain handshake and GET", "response", Mode.SAME_PACKET,
                (config, trace, base) -> {
                    trace.addTlsAction(control());
                    trace.addTlsAction(request(0));
                });

        // P: a payload split over two frames.
        int n = 0;
        for (Mode mode : Mode.values()) {
            n++;
            probe("P" + n, "ClientHello in two CRYPTO frames (Initial)", "response", mode,
                    (config, trace, base) -> {
                        ((SendAction) base.get(0))
                                .setConfiguredQuicFrames(
                                        list(new CryptoFrame(150), new CryptoFrame()));
                        trace.addTlsAction(control());
                        trace.addTlsAction(request(0));
                    });
        }
        for (Mode mode : Mode.values()) {
            n++;
            probe("P" + n, "Finished in two CRYPTO frames (Handshake)", "response", mode,
                    (config, trace, base) -> {
                        ((SendAction) base.get(2))
                                .setConfiguredQuicFrames(
                                        list(new CryptoFrame(10), new CryptoFrame()));
                        trace.addTlsAction(control());
                        trace.addTlsAction(request(0));
                    });
        }
        for (Mode mode : Mode.values()) {
            n++;
            String expect = mode == Mode.COALESCED ? "datagram dropped" : "response";
            probe("P" + n, "GET in two STREAM frames (1-RTT)", expect, mode,
                    (config, trace, base) -> {
                        trace.addTlsAction(control());
                        byte[] a = Arrays.copyOfRange(GET, 0, 7);
                        byte[] b = Arrays.copyOfRange(GET, 7, GET.length);
                        trace.addTlsAction(
                                new SendAction(
                                        new StreamFrame(a, 0, 0, false),
                                        new StreamFrame(b, 0, a.length, true)));
                    });
        }

        // F: a frame type the packet type does not allow, beside the normal
        // payload. `first` puts it before the CRYPTO frame.
        for (Map.Entry<String, Supplier<QuicFrame>> frame : forbiddenBeforeOneRtt().entrySet()) {
            for (boolean first : new boolean[] {false, true}) {
                for (Mode mode : Mode.values()) {
                    String order = first ? " before CRYPTO" : " after CRYPTO";
                    probe("F-initial-" + frame.getKey() + (first ? "-first" : ""),
                            frame.getKey() + " in an Initial packet," + order,
                            "PROTOCOL_VIOLATION", mode,
                            (config, trace, base) -> {
                                QuicFrame f = frame.getValue().get();
                                ((SendAction) base.get(0))
                                        .setConfiguredQuicFrames(
                                                first
                                                        ? list(f, new CryptoFrame())
                                                        : list(new CryptoFrame(), f));
                            });
                    probe("F-handshake-" + frame.getKey() + (first ? "-first" : ""),
                            frame.getKey() + " in a Handshake packet," + order,
                            "PROTOCOL_VIOLATION", mode,
                            (config, trace, base) -> {
                                QuicFrame f = frame.getValue().get();
                                ((SendAction) base.get(2))
                                        .setConfiguredQuicFrames(
                                                first
                                                        ? list(f, new CryptoFrame())
                                                        : list(new CryptoFrame(), f));
                            });
                }
            }
        }
        for (Mode mode : new Mode[] {Mode.SAME_PACKET, Mode.DATAGRAMS}) {
            probe("F-1rtt-NEW_TOKEN", "NEW_TOKEN from the client in 1-RTT, with the GET",
                    "PROTOCOL_VIOLATION", mode,
                    (config, trace, base) -> {
                        trace.addTlsAction(control());
                        trace.addTlsAction(
                                new SendAction(new NewTokenFrame(), new StreamFrame(GET, 0, 0, true)));
                    });
            probe("F-1rtt-HANDSHAKE_DONE", "HANDSHAKE_DONE from the client in 1-RTT, with the GET",
                    "PROTOCOL_VIOLATION", mode,
                    (config, trace, base) -> {
                        trace.addTlsAction(control());
                        trace.addTlsAction(
                                new SendAction(
                                        new HandshakeDoneFrame(), new StreamFrame(GET, 0, 0, true)));
                    });
        }

        // S: stream frames in conflicting orders (1-RTT).
        n = 0;
        for (boolean reset : new boolean[] {false, true}) {
            for (Mode mode : new Mode[] {Mode.SAME_PACKET, Mode.DATAGRAMS}) {
                for (boolean first : new boolean[] {true, false}) {
                    n++;
                    String name = reset ? "RESET_STREAM" : "STOP_SENDING";
                    probe("S" + n,
                            name + (first ? " then STREAM" : " after STREAM") + " on one stream",
                            "no close", mode,
                            (config, trace, base) -> {
                                trace.addTlsAction(control());
                                QuicFrame f =
                                        reset
                                                ? new ResetStreamFrame(0, 0x10c, GET.length)
                                                : new StopSendingFrame(0, 0x10c);
                                QuicFrame s = new StreamFrame(GET, 0, 0, true);
                                trace.addTlsAction(
                                        first ? new SendAction(f, s) : new SendAction(s, f));
                            });
                }
            }
        }
        probe("S9", "STREAM on stream 8 with 0 and 4 never used", "response", Mode.SAME_PACKET,
                (config, trace, base) -> {
                    trace.addTlsAction(control());
                    trace.addTlsAction(request(8));
                });

        // Beyond the paper: stream frames that must end the connection.
        probe("X1", "RESET_STREAM with a final size below the data sent", "FINAL_SIZE_ERROR",
                Mode.SAME_PACKET,
                (config, trace, base) -> {
                    trace.addTlsAction(control());
                    trace.addTlsAction(
                            new SendAction(
                                    new StreamFrame(GET, 0, 0, false),
                                    new ResetStreamFrame(0, 0x10c, 1)));
                });
        probe("X2", "STREAM on a server-initiated unidirectional stream", "STREAM_STATE_ERROR",
                Mode.SAME_PACKET,
                (config, trace, base) -> {
                    trace.addTlsAction(control());
                    trace.addTlsAction(new SendAction(new StreamFrame(GET, 3, 0, false)));
                });
        probe("X3", "STOP_SENDING for a server stream that was never opened", "STREAM_STATE_ERROR",
                Mode.SAME_PACKET,
                (config, trace, base) -> {
                    trace.addTlsAction(control());
                    trace.addTlsAction(new SendAction(new StopSendingFrame(1, 0)));
                });
        probe("X4", "MAX_STREAM_DATA for a server stream that was never opened",
                "STREAM_STATE_ERROR", Mode.SAME_PACKET,
                (config, trace, base) -> {
                    trace.addTlsAction(control());
                    trace.addTlsAction(new SendAction(new MaxStreamDataFrame(1, 1 << 20)));
                });
        probe("X5", "STREAM past the stream limit (stream 4000)", "STREAM_LIMIT_ERROR",
                Mode.SAME_PACKET,
                (config, trace, base) -> {
                    trace.addTlsAction(control());
                    trace.addTlsAction(request(4000));
                });
    }
}
