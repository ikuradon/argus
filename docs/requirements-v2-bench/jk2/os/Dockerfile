FROM opensearchproject/opensearch:3.5.0
COPY sudachi.zip /tmp/sudachi.zip
RUN /usr/share/opensearch/bin/opensearch-plugin install --batch file:///tmp/sudachi.zip analysis-icu analysis-kuromoji
COPY sudachi-dictionary-20260723/system_core.dic /usr/share/opensearch/config/sudachi/system_core.dic
