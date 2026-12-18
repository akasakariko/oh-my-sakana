# Oh My Sakana（OMS）へのコントリビューション

[English](CONTRIBUTING.md) | [日本語](CONTRIBUTING_JA.md)

[OMS の Issue](https://github.com/akasakariko/oh-my-sakana/issues) およびプルリクエスト（PR）を歓迎しますが、いかなるコントリビューションに対しても、レビュー、返信、またはマージを行うことをお約束するものではありません。OMS のメンテナーは現在の優先事項に合致するもののみを処理し、PRをそのままマージする場合もあれば、レビューせずにクローズする場合、または内部的な変更として取り込む場合もあります。IssueやPRには、機密情報（シークレット）や非公開データを含めないでください。

作業を開始する前に、まずIssueを作成し、メンテナーが対象範囲（スコープ内）であることを確認するまでお待ちください。

## プルリクエスト

- 確認済みのIssueをリンクしてください。
- 変更内容は焦点を絞ったものとし、どのようにテストしたかを説明してください。
- サードパーティのコードやアセットを追加する場合は、そのライセンスが OMS での利用および再配布を許可している場合に限ります。各コンポーネントの出典、バージョン、ライセンス、および必要な著作権表示をPR内に明記してください。
- マージコミット以外のすべてのコミットに署名（Sign-off）を行ってください（`git commit -s`）。

## ライセンスおよびDCO（Developer Certificate of Origin）

ご自身の成果物を提出することにより、お客様はその成果物が [Apache License, Version 2.0](LICENSE) の下でライセンスされること（サードパーティ製コンポーネントはそれぞれのライセンスを保持します）に同意し、マージコミット以外のすべてのコミットにコミット作成者と一致する `Signed-off-by: Your Name <you@example.com>` トレーラーを付与することで、[Developer Certificate of Origin, version 1.1](https://developercertificate.org/) の記載事項を証明したものとみなされます（これによりお客様の著作権がSakana AIに譲渡されることはありません）。雇用主が成果物の権利を保有する可能性がある場合は、PRを作成する前に提出の権限があることをご確認ください。

## セキュリティ

公開のIssueやPRで脆弱性を報告しないでください。[OMS のサポート案内](SUPPORT.md#security-vulnerabilities)をご覧ください。上流の Sakana Code にも影響する場合は、[上流のセキュリティポリシー](SECURITY_JA.md)をご参照ください。
