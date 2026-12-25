"""Source fingerprints of the pypdf classes the kernels were tested against."""

DIGESTS = {
    "FlateDecode": {
        "cd27bbb61a832bfc",  # 6.13.2 to 6.14.2
        "d1a9faae3431dcf0",  # 6.15.0 to 6.17.0
        "6c5d6cc419bc4cee",  # 6.18.0 to 6.21.2
        "3c4df48a83f0ef05",  # 6.21.3 to 6.21.4
        "0baf4c67b8192d3b",  # 7.0.0 to 7.1.0
        "630ae1a5327dca2e",  # 7.1.1 to 7.3.1
        "8c36085e49fd052e",  # 7.4.0 to master
    },
    "Predictor": {
        "a9900fdd891f8a8a",  # 7.4.0 to 7.4.2
        "163ee9ca0f96550a",  # master
    },
    "LzwCodec": {
        "54b1124669766ad6",  # 6.13.2 to 6.21.1
        "9dc1ab81e66dd8e7",  # 6.21.2 to 6.21.4
        "bbc5560b2fef1571",  # 7.0.0 to 7.4.2
        "30d020503d1fba7e",  # master
    },
    "RunLengthDecode": {
        "1ceb49e090b9ccb6",  # 6.13.2 to 6.17.0
        "a40b300396af2507",  # 6.18.0 to 6.21.4
        "aa729466dec89522",  # 7.0.0 to master
    },
    "ASCII85Decode": {
        "31a8b18b70055ab6",  # 6.13.2 to 6.21.4
        "c33f876d681ad75b",  # 7.0.0 to 7.3.1
        "877456e2099aa871",  # 7.4.0
        "57bf12da35f6c378",  # 7.4.1 to master
    },
    "CryptRC4": {
        "05efb04e5712b515",  # 6.13.2 to 7.0.1
        "eb2c4884cfef2edf",  # 7.1.0 to master
    },
}
