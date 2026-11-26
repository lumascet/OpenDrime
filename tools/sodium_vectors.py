# secretbox + scrypt vectors from the libsodium.dll shipped with the Drime desktop app
import ctypes, sys
L = ctypes.CDLL(sys.argv[1]); assert L.sodium_init() >= 0
key = bytes([5]*32); nonce = bytes(range(24)); msg = b"drime vault test message"
out = ctypes.create_string_buffer(len(msg)+16)
L.crypto_secretbox_easy(out, msg, ctypes.c_ulonglong(len(msg)), nonce, key)
print("BOX", out.raw.hex())
dk = ctypes.create_string_buffer(80); salt = bytes(range(16)); pw = b"correct horse"
r = L.crypto_pwhash_scryptsalsa208sha256_ll(pw, ctypes.c_size_t(len(pw)), salt, ctypes.c_size_t(16), ctypes.c_uint64(16384), ctypes.c_uint32(8), ctypes.c_uint32(1), dk, ctypes.c_size_t(80))
print("SCRYPT", r, dk.raw.hex())
