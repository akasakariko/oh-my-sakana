# Offline operator packaging (both targets). The context is a clean, reviewed
# public staging directory, never the project checkout or the user's home.
ARG RUNTIME
FROM ${RUNTIME} AS build
ARG GUEST
ARG TOOLCHAIN
ARG VENDOR
COPY guest.py /probe.py
COPY seal.py /seal.py
COPY source/ /source/
COPY toolchain/ /toolchain/
COPY vendor/ /vendor/
RUN /usr/bin/python3 -IB /seal.py build "$GUEST" && /usr/bin/python3 -IB -c 'import json,sys; p=json.load(open("/oms-image-proof.json")); sys.exit((p["toolchain"],p["vendor"]) != tuple(sys.argv[1:]))' "$TOOLCHAIN" "$VENDOR"
LABEL io.oms.login.role="build" io.oms.login.v="1" io.oms.login.base="b1aded55c4a4c5844131ea8aecca6e2bb821983a" io.oms.login.guest=$GUEST io.oms.login.toolchain=$TOOLCHAIN io.oms.login.vendor=$VENDOR
WORKDIR /
ENTRYPOINT ["/usr/bin/python3","-I","-B","/probe.py"]

FROM ${RUNTIME} AS oracle
ARG GUEST
COPY guest.py /probe.py
COPY seal.py /seal.py
COPY oracle/ /oracle/
RUN /usr/bin/python3 -IB /seal.py oracle "$GUEST" && mkdir /candidate && touch /candidate/oms
LABEL io.oms.login.role="oracle" io.oms.login.v="1" io.oms.login.base="b1aded55c4a4c5844131ea8aecca6e2bb821983a" io.oms.login.guest=$GUEST
WORKDIR /
ENTRYPOINT ["/usr/bin/python3","-I","-B","/probe.py"]
