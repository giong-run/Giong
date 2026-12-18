"""The logit bias that makes a model of random weights call a tool.

    python3 tool_bias.py LLAMA_CPP_DIR MODEL.gguf > bias.json

With qwen3-tools.jinja, llama.cpp lets the answer to a request with
"tool_choice": "required" begin with any text and holds it to the grammar of
a call only from the token <tool_call> on. A model of random weights rarely
picks that token, and inside the call it keeps picking the white space the
grammar allows. The bias makes, where the grammar allows them, the end of
the answer win over <tool_call> (one call per answer, once a call is
written), <tool_call> win over the rest (the answer begins with a call), and
</tool_call> win over a comma that would start a second call in the same
tag; it bans the tokens that are white space only."""
import json, sys
sys.path.insert(0, sys.argv[1] + '/gguf-py')
import gguf
f = gguf.GGUFReader(sys.argv[2]).fields['tokenizer.ggml.tokens']
tokens = [bytes(f.parts[i]).decode('utf-8', 'replace') for i in f.data]
# Byte-level BPE writes space, newline, tab and carriage return as these.
white = set('\u0120\u010a\u0109\u010d')
bias = {str(i): False for i, t in enumerate(tokens) if t and set(t) <= white}
bias[str(tokens.index('</tool_call>'))] = 50
bias[str(tokens.index('<tool_call>'))] = 100
for end in ('<|im_end|>', '<|endoftext|>'):
    bias[str(tokens.index(end))] = 200
print(json.dumps(bias, separators=(',', ':')))
