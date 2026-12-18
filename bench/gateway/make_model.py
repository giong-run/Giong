"""A GGUF with Qwen3-0.6B's shapes and random weights (Q8_0), with Qwen2's
vocabulary from llama.cpp's models/ggml-vocab-qwen2.gguf. Hugging Face is
not reachable from this machine; the engine's work per token is the same
as with the real weights, the text is not."""
import sys, numpy as np
sys.path.insert(0, sys.argv[1] + '/gguf-py')
import gguf
out = sys.argv[2]
L, D, H, KV, HD, F = 28, 1024, 16, 8, 128, 3072
if len(sys.argv) > 3 and sys.argv[3] == 'small':
    # A small model of the same architecture, for runs that must read long
    # prompts on one CPU.
    L, D, H, KV, HD, F = 8, 512, 8, 4, 64, 1536
V = 151936
rd = gguf.GGUFReader(sys.argv[1] + '/models/ggml-vocab-qwen2.gguf')
def field(name):
    f = rd.fields[name]
    return f
def strs(name):
    f = field(name); return [bytes(f.parts[i]).decode('utf-8', 'surrogateescape') for i in f.data]
def scalar(name):
    f = field(name); return f.parts[f.data[0]].tolist()[0]
w = gguf.GGUFWriter(out, 'qwen3')
w.add_name('qwen3-shape-random')
w.add_block_count(L); w.add_context_length(40960); w.add_embedding_length(D)
w.add_feed_forward_length(F); w.add_head_count(H); w.add_head_count_kv(KV)
w.add_key_length(HD); w.add_value_length(HD)
w.add_rope_freq_base(1000000.0); w.add_layer_norm_rms_eps(1e-6)
w.add_file_type(gguf.LlamaFileType.MOSTLY_Q8_0)
w.add_tokenizer_model('gpt2'); w.add_tokenizer_pre('qwen2')
# Qwen2's vocabulary leaves 151646 on as padding; Qwen2.5 and Qwen3 put
# their added tokens there, among them <tool_call> (151657), which
# llama.cpp's tool-call grammar for the Qwen template begins with.
ADDED = ['<|object_ref_start|>', '<|object_ref_end|>', '<|box_start|>', '<|box_end|>',
         '<|quad_start|>', '<|quad_end|>', '<|vision_start|>', '<|vision_end|>',
         '<|vision_pad|>', '<|image_pad|>', '<|video_pad|>', '<tool_call>', '</tool_call>',
         '<|fim_prefix|>', '<|fim_middle|>', '<|fim_suffix|>', '<|fim_pad|>',
         '<|repo_name|>', '<|file_sep|>', '<tool_response>', '</tool_response>',
         '<think>', '</think>']
tokens = strs('tokenizer.ggml.tokens')
assert all(t.startswith('[PAD') for t in tokens[151646:151646 + len(ADDED)])
tokens[151646:151646 + len(ADDED)] = ADDED
w.add_token_list(tokens)
f = field('tokenizer.ggml.token_type'); w.add_token_types([int(f.parts[i][0]) for i in f.data])
w.add_token_merges(strs('tokenizer.ggml.merges'))
w.add_eos_token_id(scalar('tokenizer.ggml.eos_token_id'))
w.add_bos_token_id(scalar('tokenizer.ggml.bos_token_id'))
w.add_pad_token_id(scalar('tokenizer.ggml.padding_token_id'))
w.add_add_bos_token(False)
w.add_chat_template(bytes(field('tokenizer.chat_template').parts[field('tokenizer.chat_template').data[0]]).decode())
rng = np.random.default_rng(1)
def mat(o, i, name):
    a = (rng.standard_normal((o, i), dtype=np.float32) * 0.02)
    q = gguf.quants.quantize(a, gguf.GGMLQuantizationType.Q8_0)
    w.add_tensor(name, q, raw_dtype=gguf.GGMLQuantizationType.Q8_0)
def ones(n, name):
    w.add_tensor(name, np.ones(n, dtype=np.float32))
mat(V, D, 'token_embd.weight'); ones(D, 'output_norm.weight')
for l in range(L):
    p = f'blk.{l}.'
    ones(D, p + 'attn_norm.weight'); ones(D, p + 'ffn_norm.weight')
    ones(HD, p + 'attn_q_norm.weight'); ones(HD, p + 'attn_k_norm.weight')
    mat(H * HD, D, p + 'attn_q.weight'); mat(KV * HD, D, p + 'attn_k.weight')
    mat(KV * HD, D, p + 'attn_v.weight'); mat(D, H * HD, p + 'attn_output.weight')
    mat(F, D, p + 'ffn_gate.weight'); mat(F, D, p + 'ffn_up.weight'); mat(D, F, p + 'ffn_down.weight')
w.write_header_to_file(); w.write_kv_data_to_file(); w.write_tensors_to_file(); w.close()
print('wrote', out)
